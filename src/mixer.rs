//! The mixer the audio callback owns. Game threads never touch it: they send
//! [`Command`]s down a lock-free queue, and read state back from [`State`],
//! which the mixer publishes after every block. Nothing here renders a
//! `SoundDoc`: every render happens on the sending side, before the command.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::sections::{Sections, SectionsLayer};
use crate::sfx::{Playback, Voices};
use crate::{Limiter, SectionEntry, TonoConfig};
use tono_core::adaptive::{AdaptiveMusic, LoopBuffer, Quantize, Stinger};
use tono_core::instrument::{Instrument, Note};
use tono_core::runtime::AudioSource;

/// The most commands one block applies, so a flood of them cannot starve the
/// output; the rest wait for the next block.
const COMMANDS_PER_BLOCK: usize = 256;

/// No section sounding, in [`State::current_section`].
pub(crate) const NO_SECTION: usize = usize::MAX;

/// Scratch the mixer allocates up front, in frames: covers the callback's
/// chunk and the headless drain without allocating on the audio thread.
const SCRATCH_FRAMES: usize = 1024;

/// How long a master gain change ramps.
const MASTER_RAMP_MS: f32 = 10.0;

/// One change for the mixer, built (and rendered) on the sending thread.
pub(crate) enum Command {
    Play(Playback),
    Stop(u64),
    MaxVoices(usize),
    Gain(u64, f32),
    /// Left/right levels and a ramp length in frames.
    Levels(u64, [f32; 2], u32),
    Layer(LoopBuffer, f32),
    Intensity(f32),
    IntensityAt(f32, Quantize),
    Stinger(Stinger),
    StingerAt(Stinger, Quantize),
    /// Pause or resume the music, fading over this many frames first.
    Pause(bool, u32),
    /// Hold the music while the app is unfocused or suspended, with a fade.
    Suspend(bool, u32),
    Reset(u64),
    Tempo(f32, u32),
    Duck(f32, Duration),
    Section(LoopBuffer),
    Transition(usize, Quantize, SectionEntry),
    Instrument(Box<Instrument>),
    NoteOn(usize, Note, f32),
    NoteOff(usize, Note),
    Bend(usize, f32),
    MasterGain(f32),
    /// A target and a ramp length in frames.
    MusicGain(f32, u32),
}

/// What the game reads back without reaching the mixer. The mixer stores
/// after each block; the game-side fields are written by `TonoAudio` itself.
pub(crate) struct State {
    /// Music frames played since the last reset the mixer has applied.
    pub(crate) position: AtomicU64,
    /// The last reset the mixer applied (see `resets`).
    pub(crate) reset_seen: AtomicU64,
    /// Resets the game has asked for. While `reset_seen` lags it, the music
    /// clock reads 0: the reset is on its way.
    pub(crate) resets: AtomicU64,
    /// The sounding section, or [`NO_SECTION`].
    pub(crate) current_section: AtomicUsize,
    /// Whether the game has paused the music.
    pub(crate) paused: AtomicBool,
}

impl Default for State {
    fn default() -> Self {
        State {
            position: AtomicU64::new(0),
            reset_seen: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            current_section: AtomicUsize::new(NO_SECTION),
            paused: AtomicBool::new(false),
        }
    }
}

impl State {
    /// The music clock as of the newest block, or 0 while a reset is queued.
    pub(crate) fn position_frames(&self) -> u64 {
        if self.reset_seen.load(Ordering::Acquire) != self.resets.load(Ordering::Acquire) {
            return 0;
        }
        self.position.load(Ordering::Acquire)
    }
}

/// Sound effects, the adaptive music bed and live instruments, summed to
/// stereo. Owned by the audio callback (or the headless drain).
pub(crate) struct Mixer {
    commands: Receiver<Command>,
    state: Arc<State>,
    sample_rate: u32,
    pub(crate) voices: Voices,
    pub(crate) music: AdaptiveMusic,
    /// The bed's first layer; only this thread touches it.
    sections: Arc<Mutex<Sections>>,
    instruments: Vec<Instrument>,
    scratch: Vec<f32>,
    master_gain: Ramp,
    music_gain: Ramp,
    /// The fade a held bed goes silent through before it pauses.
    hold: Ramp,
    limiter: Option<LimiterState>,
    /// The newest reset applied, published with the position it produced.
    reset_seen: u64,
    paused: bool,
    suspended: bool,
    published_section: usize,
}

impl Mixer {
    pub(crate) fn new(
        sample_rate: u32,
        commands: Receiver<Command>,
        state: Arc<State>,
        config: &TonoConfig,
    ) -> Self {
        // The sections play as the bed's first layer, always at full gain.
        let sections = Arc::new(Mutex::new(Sections::new(sample_rate)));
        let mut music = AdaptiveMusic::new(sample_rate);
        music.add_layer(SectionsLayer(sections.clone()), 0.0);
        Mixer {
            commands,
            state,
            sample_rate,
            voices: Voices::new(sample_rate),
            music,
            sections,
            instruments: Vec::with_capacity(8),
            scratch: vec![0.0; SCRATCH_FRAMES * 2],
            master_gain: Ramp::new(1.0),
            music_gain: Ramp::new(1.0),
            hold: Ramp::new(1.0),
            limiter: config.limiter.map(|l| LimiterState::new(l, sample_rate)),
            reset_seen: 0,
            paused: false,
            suspended: false,
            published_section: NO_SECTION,
        }
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Apply queued commands, then mix one block of interleaved stereo.
    pub(crate) fn fill(&mut self, out: &mut [f32]) {
        self.apply_commands();
        let len = out.len();
        self.voices.fill(out);
        if self.scratch.len() < len {
            self.scratch.resize(len, 0.0);
        }
        // Add the music bed, then each live instrument, through the scratch.
        // A held bed pauses on the frame its fade lands, mid-block or not.
        let frames = len / 2;
        let fading_out = self.holding() && !self.music.is_paused();
        let until = if fading_out {
            (self.hold.remaining() as usize).min(frames)
        } else {
            frames
        };
        self.music.fill(&mut self.scratch[..until * 2]);
        if fading_out && until < frames {
            self.music.pause();
            self.music.fill(&mut self.scratch[until * 2..len]);
        }
        for (o, s) in out
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(self.scratch[..len].as_chunks::<2>().0)
        {
            let g = self.music_gain.tick() * self.hold.tick();
            o[0] += s[0] * g;
            o[1] += s[1] * g;
        }
        for inst in &mut self.instruments {
            inst.fill(&mut self.scratch[..len]);
            for (o, &s) in out.iter_mut().zip(&self.scratch[..len]) {
                *o += s;
            }
        }
        // Master gain, the optional limiter, then the clamp.
        for o in out.as_chunks_mut::<2>().0 {
            let g = self.master_gain.tick();
            // A sum of even finite gains can overflow. Keep invalid values
            // out of the limiter's state and the device buffer.
            let mut l = finite_or_zero(o[0] * g);
            let mut r = finite_or_zero(o[1] * g);
            if let Some(limiter) = &mut self.limiter {
                let g = limiter.gain(l, r);
                (l, r) = (l * g, r * g);
            }
            o[0] = l.clamp(-1.0, 1.0);
            o[1] = r.clamp(-1.0, 1.0);
        }
        self.publish();
    }

    fn apply_commands(&mut self) {
        for _ in 0..COMMANDS_PER_BLOCK {
            let Ok(command) = self.commands.try_recv() else {
                return;
            };
            self.apply(command);
        }
    }

    fn apply(&mut self, command: Command) {
        let sr = self.sample_rate;
        match command {
            Command::Play(voice) => self.voices.play(voice),
            Command::MaxVoices(max) => self.voices.set_max(max),
            Command::Stop(voice) => {
                if let Some(v) = self.voices.get_mut(voice) {
                    v.stop(ms_frames(8.0, sr));
                }
            }
            Command::Gain(voice, gain) => {
                if let Some(v) = self.voices.get_mut(voice) {
                    v.gain.to(gain.max(0.0), ms_frames(20.0, sr));
                }
            }
            Command::Levels(voice, [l, r], frames) => {
                if let Some(v) = self.voices.get_mut(voice) {
                    let (gain, pan) = gain_and_pan(l, r);
                    v.gain.to(gain, frames);
                    v.pan.to(pan, frames);
                }
            }
            Command::Layer(stem, fade_in_at) => {
                self.music.add_layer(stem, fade_in_at);
            }
            // NaN would switch every layer off, the sections with them.
            Command::Intensity(x) => self.music.set_intensity(finite_or_zero(x)),
            Command::IntensityAt(x, q) => self.music.set_intensity_at(finite_or_zero(x), q),
            Command::Stinger(stinger) => self.music.play_stinger(&stinger),
            Command::StingerAt(stinger, q) => self.music.play_stinger_at(&stinger, q),
            Command::Pause(paused, fade) => {
                self.paused = paused;
                self.hold_music(fade);
            }
            Command::Suspend(suspended, fade) => {
                self.suspended = suspended;
                self.hold_music(fade);
            }
            Command::Reset(epoch) => {
                self.music.reset();
                self.reset_seen = epoch;
            }
            Command::Tempo(bpm, beats_per_bar) => {
                self.music.set_tempo(bpm, beats_per_bar);
                crate::lock(&self.sections).set_tempo(bpm, beats_per_bar);
            }
            Command::Duck(depth, release) => self.music.duck(depth, release),
            Command::Section(buffer) => {
                crate::lock(&self.sections).add(buffer);
            }
            Command::Transition(section, q, entry) => {
                crate::lock(&self.sections).transition_to(section, q, entry);
            }
            Command::Instrument(inst) => self.instruments.push(*inst),
            Command::NoteOn(i, note, velocity) => {
                if let Some(inst) = self.instruments.get_mut(i) {
                    inst.note_on(note, velocity);
                }
            }
            Command::NoteOff(i, note) => {
                if let Some(inst) = self.instruments.get_mut(i) {
                    inst.note_off(note);
                }
            }
            Command::Bend(i, semitones) => {
                if let Some(inst) = self.instruments.get_mut(i) {
                    inst.set_bend(semitones);
                }
            }
            Command::MasterGain(gain) => self.master_gain.to(gain, ms_frames(MASTER_RAMP_MS, sr)),
            Command::MusicGain(gain, frames) => self.music_gain.to(gain, frames),
        }
    }

    fn holding(&self) -> bool {
        self.paused || self.suspended
    }

    /// Pause the bed while the game or the app's focus asks for it: fade it
    /// out over `fade` frames and pause it when the fade lands (`fill` does
    /// that), or resume it at once and fade it back in.
    fn hold_music(&mut self, fade: u32) {
        if self.holding() {
            self.hold.to(0.0, fade);
            if fade == 0 {
                self.music.pause();
            }
        } else {
            self.music.resume();
            self.hold.to(1.0, fade);
        }
    }

    /// Store what the game reads back. The position goes first: a reader that
    /// sees this block's `reset_seen` then sees a post-reset position.
    fn publish(&mut self) {
        let state = &self.state;
        state
            .position
            .store(self.music.position_frames(), Ordering::Release);
        state.reset_seen.store(self.reset_seen, Ordering::Release);
        let section = crate::lock(&self.sections).current().unwrap_or(NO_SECTION);
        if section != self.published_section {
            self.published_section = section;
            state.current_section.store(section, Ordering::Release);
        }
    }
}

/// A linear per-frame ramp, as the engine's faders move.
#[derive(Clone, Copy)]
pub(crate) struct Ramp {
    value: f32,
    target: f32,
    step: f32,
    remaining: u32,
}

impl Ramp {
    pub(crate) fn new(value: f32) -> Self {
        Ramp {
            value,
            target: value,
            step: 0.0,
            remaining: 0,
        }
    }

    /// Head for `target` over `frames` (0 jumps there).
    pub(crate) fn to(&mut self, target: f32, frames: u32) {
        self.target = target;
        if frames == 0 {
            self.value = target;
            self.remaining = 0;
        } else {
            self.step = (target - self.value) / frames as f32;
            self.remaining = frames;
        }
    }

    /// Advance one frame and return the value.
    pub(crate) fn tick(&mut self) -> f32 {
        if self.remaining > 0 {
            self.value += self.step;
            self.remaining -= 1;
            if self.remaining == 0 {
                self.value = self.target;
            }
        }
        self.value
    }

    /// Frames left until the target.
    pub(crate) fn remaining(&self) -> u32 {
        self.remaining
    }

    pub(crate) fn at_target(&self) -> bool {
        self.remaining == 0
    }
}

fn finite_or_zero(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

/// `ms` milliseconds in frames, rounded as [`tono_core::runtime::Tween::ms`] rounds.
pub(crate) fn ms_frames(ms: f32, sample_rate: u32) -> u32 {
    (ms / 1000.0 * sample_rate as f32).round().max(0.0) as u32
}

/// The engine's balance law: unity at centre, the far side attenuated.
pub(crate) fn balance(pan: f32) -> (f32, f32) {
    let l = if pan <= 0.0 { 1.0 } else { 1.0 - pan };
    let r = if pan >= 0.0 { 1.0 } else { 1.0 + pan };
    (l, r)
}

/// The gain and balance-law pan that put `l` and `r` on the two sides.
pub(crate) fn gain_and_pan(l: f32, r: f32) -> (f32, f32) {
    let gain = l.max(r);
    let pan = if gain <= 0.0 {
        0.0
    } else if l >= r {
        r / l - 1.0
    } else {
        1.0 - l / r
    };
    (gain, pan)
}

/// The output limiter's running gain.
struct LimiterState {
    ceiling: f32,
    /// Per-frame one-pole release coefficient.
    release: f32,
    gain: f32,
}

impl LimiterState {
    fn new(limiter: Limiter, sample_rate: u32) -> Self {
        let frames = (limiter.release.as_secs_f32() * sample_rate as f32).max(1.0);
        LimiterState {
            ceiling: limiter.ceiling.clamp(0.0, 1.0),
            release: -libm::expm1f(-1.0 / frames),
            gain: 1.0,
        }
    }

    /// The gain for this frame: instant attack, smooth release.
    fn gain(&mut self, l: f32, r: f32) -> f32 {
        let peak = l.abs().max(r.abs());
        let wanted = if peak > self.ceiling {
            self.ceiling / peak
        } else {
            1.0
        };
        self.gain = if wanted < self.gain {
            wanted
        } else {
            self.gain + (wanted - self.gain) * self.release
        };
        self.gain
    }
}
