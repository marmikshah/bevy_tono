# bevy_tono

Play deterministic sound effects and adaptive music from [Bevy](https://bevyengine.org)
systems. Register a sound once, trigger it on a game event, and let
[tono](https://github.com/marmikshah/tono) handle rendering and playback.

## Play a sound on Space

This example uses Bevy 0.19 and Rust 1.95 or newer. `bevy_tono` re-exports
`tono_core`. The example uses `serde_json` to read a sound recipe.

```toml
[dependencies]
bevy = "0.19"
bevy_tono = "0.8"
serde_json = "1"
```

```rust
use bevy::prelude::*;
use bevy_tono::{Sound, TonoAudio, TonoPlugin};
use bevy_tono::tono_core::dsl::SoundDoc;

#[derive(Resource)]
struct Blip(Sound);

fn main() {
    App::new()
        .add_plugins(DefaultPlugins)
        .add_plugins(TonoPlugin)          // sets up audio + inserts TonoAudio
        .add_systems(Startup, setup)
        .add_systems(Update, on_jump)
        .run();
}

fn setup(mut commands: Commands, audio: Res<TonoAudio>) {
    let doc: SoundDoc = serde_json::from_str(r#"{
        "name": "blip", "duration": 0.15, "engine": 5,
        "root": { "type": "mul", "inputs": [
            { "type": "sine", "freq": 880 },
            { "type": "env", "a": 0.002, "d": 0.08, "s": 0.0, "r": 0.02 }
        ] }
    }"#).expect("valid blip");
    let blip = audio.register(&doc);
    audio.prewarm(blip);
    commands.insert_resource(Blip(blip));
}

fn on_jump(keys: Res<ButtonInput<KeyCode>>, audio: Res<TonoAudio>, blip: Res<Blip>) {
    if keys.just_pressed(KeyCode::Space) {
        audio.play(blip.0);
    }
}
```

Run `cargo run --example play` in this repository to hear the effect over
an adaptive music bed.

### Upgrading from 0.7

Update to `bevy_tono` 0.8 **before** resolving `tono-core` 1.13. The 0.7
plugin prepared effects on a different engine from the one playing them.
Core 1.13 rejects those voices, so effects could go silent. Version 0.8
works with both core 1.12 and 1.13 using the same game code. Engine 5
remains the default. Recipes with `"engine": 6` require core 1.13.

## What you get

`TonoAudio` (a Bevy `Resource`):

| method | what it does |
| --- | --- |
| `register(&doc) -> Sound` | load a `SoundDoc` once (resampled to the device rate) |
| `play(sound) -> Voice` | fire a one-shot; the engine reclaims it when done (the first play renders, later plays reuse it) |
| `play_looping(sound)` / `stop(voice)` / `set_gain(voice, g)` | looping voices + control |
| `music_layer(&doc, fade_in_at)` | add an intensity-gated music stem |
| `set_intensity(0..1)` | cross-fade the music bed with the action |
| `stinger(&doc)` | fire a one-shot over the music |
| `render_stinger(&doc) -> Stinger` / `play_stinger_at(&stinger, q)` | render a stinger on any thread, then fire it — `Quantize::AtBeat(n)` lands it on a beat you computed first |
| `set_master_gain(0..1)` | global volume — scales the whole bus (SFX + music), ramped |
| `play_with(sound, Play)` | a voice with gain, pan, rate, lowpass, priority, looping |
| `register_with(&doc, Variation)` / `prewarm(sound)` | per-play variation; render off the game thread |
| `set_max_voices(n)` | voice cap with `Priority` stealing |
| `set_levels(voice, [l, r], ramp)` / `set_music_gain(g, ramp)` | slewed bed levels; a music fader |
| `transition_to_section_with(s, q, SectionEntry)` | resume a section, or count bars from its entry |
| `play_song(&Song)` | compile a catalog [`Song`] and bed it as looping music |
| `preset(name) -> InstrumentId` | register a live, playable instrument from a factory preset |
| `note_on(inst, note, vel)` / `note_off(inst, note)` / `set_bend(inst, semis)` | play it note-by-note |

Or make sound by **message** — a system that never touches the audio resource:

```rust
fn shoot(mut sfx: MessageWriter<PlaySfx>, laser: Res<Laser>) {
    sfx.write(PlaySfx::new(laser.0).with_gain(0.8));
}

fn play_note(mut on: MessageWriter<PlayNote>, synth: Res<Synth>) {
    on.write(PlayNote::new(synth.0, Note::C4).with_velocity(0.9)); // + StopNote to release
}
```

`TonoPlugin` registers `PlaySfx` / `PlayNote` / `StopNote` and drains them each
frame. Author a whole song with the catalog + `Song` builder and hand it to
`play_song`, or play an instrument live — see `cargo run --example keys`.

### Rendering and playback

The first play renders a sound at the device rate on the calling thread.
All plays of that sound share the same stereo samples, even at different
pitches or filter settings. Each voice has independent playback controls.
Call `prewarm` during loading to move rendering to a background worker.
If playback catches a render in progress, the calling thread waits for it.

The audio callback receives ready samples. It keeps mixing while the game
renders other sounds. You can also call `render_stinger` on a worker with a
clone of `TonoAudio`. The plugin supports f32, i16 and u16 devices. Without
a device the mixer advances in real time so beats and scheduled changes
still work in headless games.

## Using it in a game

Options go in a `TonoConfig` resource inserted before the plugin; without one
everything is off and the output is as before:

```rust
app.insert_resource(TonoConfig {
    limiter: Some(Limiter::default()),   // a peak limiter on the final mix
    pause_music_on_focus_loss: true,     // fade out and hold the music while unfocused
    focus_fade: Duration::from_millis(45), // that fade (the default)
    output: Output::Headless,            // no device: captures, CI, tests
})
.add_plugins(TonoPlugin);
```

`Output::Headless` never opens a device; the same mixer drains in real time,
so the music clock, beats and quantized changes work as with one.

Per-play controls, variation and a voice cap:

```rust
let step = audio.register_with(&doc, Variation { pitch: 0.03, pan: 0.2, level: 0.1 });
audio.prewarm(step);                     // render on the prewarm worker, ready for any rate
audio.set_max_voices(24);                // lowest priority first, oldest on a tie

audio.play_with(step, Play {
    rate: 1.1,                           // pitch and length together (a resample)
    pan: -0.4,                           // the engine's balance law
    lowpass_hz: Some(2_500.0),           // a one-pole lowpass on this voice
    priority: Priority::HIGH,
    ..Play::default()                    // Play::default() is exactly `play`
});
sfx.write(PlaySfx::new(step).with_rate(0.9).with_priority(Priority::LOW));
```

Beds, music gain and sections:

```rust
let wind = audio.play_looping(wind_sound);
audio.set_levels(wind, [0.2, 0.6], Duration::from_millis(80)); // left, right, slew
// Beds are voices: music_pause and music_reset leave them playing.

audio.set_music_gain(0.5, Duration::from_millis(300));          // a music fader
audio.music_pause_fading(Duration::from_millis(45));            // fade out, then pause
audio.music_resume_fading(Duration::from_millis(45));           // resume, fade back in
audio.transition_to_section_with(cave, Quantize::Bars(4), SectionEntry {
    resume: true,      // pick the section up where it left off
    from_entry: true,  // count the 4 bars from when the sounding section entered
});
```

`set_master_gain` ramps over 10 ms rather than stepping.

Sounds are authored as `SoundDoc` JSON — see the
[tono cookbook](https://github.com/marmikshah/tono/blob/master/docs/cookbook.md)
for the vocabulary.

## Contributing

`make` is the entry point; `make help` lists the targets.

```sh
make test                 # unit tests + doctests; no audio device needed
make pre-commit-checks    # cargo fmt --check + clippy -D warnings (what CI runs)
make hooks                # run those before each commit and push
make run                  # the play example: SPACE blips, the music breathes
cargo run --example keys  # A–K play a live instrument
```

On Linux, Bevy's examples need `libasound2-dev libudev-dev libwayland-dev
libxkbcommon-dev`.

The public API lives in `src/lib.rs`. The callback owns the mixer in
`src/mixer.rs`. Sound caching, playback and voice limits live in `src/sfx.rs`.
See `src/sections.rs` for music sections and `src/output.rs` for device and
headless output. Tests in `src/tests.rs` drive the mixer directly and compare
it sample for sample with the 0.6 bus.

To test core 1.13 from a sibling checkout without changing the manifest,
use a command-line override. Verify the selected version and path before
running the suite.

```sh
core="patch.crates-io.tono-core.path=\"$(cd ../tono && pwd)/crates/tono-core\""
cargo update --config "$core" -p tono-core --precise 1.13.0
cargo tree --config "$core" -i tono-core
cargo test --config "$core" --locked
```

**Releasing.** Bump `version` in `Cargo.toml` and date its
`## X.Y.Z — YYYY-MM-DD` section in `CHANGELOG.md` through a PR. Once it is on
`master`, run **Actions → Release → Run workflow**. The workflow checks the
version is new and the changelog dated, reruns CI, then publishes to
crates.io and creates the `vX.Y.Z` tag and GitHub Release from that
changelog section. A failed run can be re-run; finished steps are skipped.

## License

Released under the [MIT License](LICENSE).
