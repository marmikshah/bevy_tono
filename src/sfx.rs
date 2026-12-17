//! The game side renders each sound once. The callback receives immutable
//! stereo samples, never a prepared voice belonging to a different engine.
use crate::mixer::{Ramp, balance, ms_frames};
use crate::{Play, Priority, Variation};
use std::sync::{Arc, OnceLock};
use tono_core::dsl::SoundDoc;

pub(crate) struct Clip {
    doc: SoundDoc,
    pub(crate) variation: Variation,
    frames: OnceLock<Arc<[[f32; 2]]>>,
}

impl Clip {
    pub(crate) fn new(doc: SoundDoc, variation: Variation) -> Self {
        Self {
            doc,
            variation,
            frames: OnceLock::new(),
        }
    }

    pub(crate) fn samples(&self) -> Arc<[[f32; 2]]> {
        self.frames
            .get_or_init(|| {
                let (left, right) = tono_core::player::render_stereo(&self.doc);
                left.into_iter().zip(right).map(|(l, r)| [l, r]).collect()
            })
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn ready(&self) -> bool {
        self.frames.get().is_some()
    }
}

/// One polyphony budget for plain, pitched and filtered voices. Insertion
/// order resolves equal priorities, independent of concurrent handle creation.
pub(crate) struct Voices {
    live: Vec<Playback>,
    limit: usize,
    declick: u32,
}

impl Voices {
    pub(crate) fn new(sample_rate: u32) -> Self {
        Self {
            live: Vec::with_capacity(64),
            limit: usize::MAX,
            declick: ms_frames(5.0, sample_rate),
        }
    }

    pub(crate) fn set_max(&mut self, max: usize) {
        self.limit = max.max(1);
        if self.live.len() <= self.limit {
            return;
        }
        // Count by priority so a large reduction takes linear time and no
        // allocation. Stop the oldest excess voices in each tier first.
        let mut excess = [0usize; 256];
        for voice in self.live.iter().filter(|v| !v.stopping) {
            excess[voice.priority.0 as usize] += 1;
        }
        let mut slots = self.limit;
        for count in excess.iter_mut().rev() {
            let keep = slots.min(*count);
            slots -= keep;
            *count -= keep;
        }
        for voice in self.live.iter_mut().filter(|v| !v.stopping) {
            let count = &mut excess[voice.priority.0 as usize];
            if *count > 0 {
                voice.stop(self.declick);
                *count -= 1;
            }
        }
        self.trim_fades(0);
    }

    // Allow one extra budget for fade-outs. Discard the oldest tails first.
    fn trim_fades(&mut self, incoming: usize) {
        let mut remove = (self.live.len() + incoming).saturating_sub(self.limit.saturating_mul(2));
        if remove > 0 {
            self.live.retain(|v| {
                if v.stopping && remove > 0 {
                    remove -= 1;
                    return false;
                }
                true
            });
        }
    }

    pub(crate) fn get_mut(&mut self, id: u64) -> Option<&mut Playback> {
        self.live.iter_mut().find(|v| v.id == id && !v.stopping)
    }

    pub(crate) fn play(&mut self, voice: Playback) {
        if self.live.len() >= self.limit {
            let active = self.live.iter().filter(|v| !v.stopping).count();
            if active >= self.limit {
                let Some(victim) = self
                    .live
                    .iter_mut()
                    .filter(|v| !v.stopping)
                    .min_by_key(|v| v.priority)
                else {
                    return;
                };
                if victim.priority > voice.priority {
                    return;
                }
                victim.stop(self.declick);
            }
            self.trim_fades(1);
        }
        self.live.push(voice);
    }

    pub(crate) fn fill(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        // Preserve the original summation order for overlapping voices.
        for direct in [true, false] {
            self.live
                .retain_mut(|v| v.direct() != direct || v.mix_into(out));
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.live.len()
    }

    #[cfg(test)]
    pub(crate) fn processed(&self) -> usize {
        self.live.iter().filter(|v| !v.direct()).count()
    }
}

/// One voice of the sample player: a resampling read head over a sound's
/// render, an optional one-pole lowpass, and the engine-style faders.
pub(crate) struct Playback {
    id: u64,
    priority: Priority,
    frames: Arc<[[f32; 2]]>,
    /// Read head, in frames.
    pos: f64,
    step: f64,
    looping: bool,
    /// One-pole coefficient (1.0 = no filter) and its per-channel state.
    coeff: f32,
    tone: [f32; 2],
    pub(crate) gain: Ramp,
    pub(crate) pan: Ramp,
    stopping: bool,
}

impl Playback {
    pub(crate) fn new(id: u64, frames: Arc<[[f32; 2]]>, play: Play, sample_rate: u32) -> Self {
        let lowpass = play.lowpass_hz.filter(|hz| hz.is_finite() && *hz > 0.0);
        let coeff = lowpass.map_or(1.0, |hz| {
            -libm::expm1f(-std::f32::consts::TAU * hz / sample_rate as f32)
        });
        let rate = if play.rate.is_finite() && play.rate > 0.0 {
            play.rate
        } else {
            1.0
        };
        let pan = if play.pan.is_nan() {
            0.0
        } else {
            play.pan.clamp(-1.0, 1.0)
        };
        Self {
            id,
            priority: play.priority,
            frames,
            pos: 0.0,
            step: rate as f64,
            looping: play.looping,
            coeff,
            tone: [0.0; 2],
            gain: Ramp::new(play.gain.max(0.0)),
            pan: Ramp::new(pan),
            stopping: false,
        }
    }

    fn direct(&self) -> bool {
        self.step == 1.0 && self.coeff == 1.0
    }

    pub(crate) fn stop(&mut self, frames: u32) {
        self.gain.to(0.0, frames.max(1));
        self.stopping = true;
    }

    /// Add this voice to `out`; false once it has nothing more to play.
    fn mix_into(&mut self, out: &mut [f32]) -> bool {
        let n = self.frames.len();
        if n == 0 {
            return false;
        }
        for frame in out.as_chunks_mut::<2>().0 {
            if self.pos >= n as f64 {
                if !self.looping {
                    return false;
                }
                self.pos %= n as f64;
            }
            let i = self.pos as usize;
            let mut lr = self.frames[i];
            if self.step != 1.0 {
                let next = if i + 1 < n {
                    i + 1
                } else if self.looping {
                    0
                } else {
                    i
                };
                let t = (self.pos - i as f64) as f32;
                for (x, y) in lr.iter_mut().zip(self.frames[next]) {
                    *x += (y - *x) * t;
                }
            }
            if self.coeff < 1.0 {
                for (state, sample) in self.tone.iter_mut().zip(lr) {
                    *state += (sample - *state) * self.coeff;
                }
                lr = self.tone;
            }
            let g = self.gain.tick();
            let (lg, rg) = balance(self.pan.tick());
            frame[0] += lr[0] * g * lg;
            frame[1] += lr[1] * g * rg;
            self.pos += self.step;
        }
        (self.looping || self.pos < n as f64) && !(self.stopping && self.gain.at_target())
    }
}
