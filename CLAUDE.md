# FastEdit

A fast, **blind-first**, single-track audio editor in the spirit of GoldWave.
Keyboard-driven, every action announced through the user's screen reader,
native accessible dialogs. Cross-platform with no second-class OS: Windows
(WASAPI shared), macOS (CoreAudio), Linux (PipeWire). Windows is built and
tested; macOS builds and launches as an app bundle (VoiceOver use not yet
checked); Linux is not built yet.

## Workspace layout

| Crate | Path | What it is |
|---|---|---|
| `fastedit-core` | `crates/fastedit-core` | Audio storage (piece table of immutable planar `f32` blocks, so cut/paste/undo are O(pieces)), `Document` (markers, cursor, undo), file I/O (Symphonia decode with gapless on; save via `io::save(path, audio, SaveFormat)`: WAV via hound, FLAC via flacenc, MP3 via LAME (`mp3lame-encoder`, statically linked, LGPL), Ogg Vorbis via `vorbis_rs`; encoders in `encode.rs` stream in blocks), time formatting. No UI or device deps. |
| `fastedit-dsp` | `crates/fastedit-dsp` | Effects. `Effect` / `Processor` traits in `lib.rs`, the registry and FastEdit's own effects in `effects.rs`, offline rendering in `render.rs`. |
| `fastedit-dsp::fastplay` | `crates/fastedit-dsp/src/fastplay/` | Rust ports of **FastPlay**'s effects (the user's own player, source at `C:\stuff\fastplay`): `reverb.rs` (Simple FDN reverb), `efx.rs` (Advanced/EFX "Room Reverb"), `basic.rs` (echo, EQ, compressor, Auto Gain, Reduce Vocals, stereo width), `dsp.rs` (shared helpers). |
| `fastedit-engine` | `crates/fastedit-engine` | Playback via cpal. UI thread → audio callback over a wait-free `rtrb` queue (`Cmd`); the callback never locks or allocates; retired objects come back through a garbage queue. `examples/play.rs` plays a file on the real device. |
| `fastedit-speech` | `crates/fastedit-speech` | Speech/braille through **Prism** (`prismer` crate, statically linked). |
| `fastedit` (app) | `app` | wxDragon (wxWidgets) UI. `state.rs` (App state, menus, transport, editing), `keys.rs` (keyboard model + menu dispatch), `settings.rs` (Settings model, ini persistence, Ctrl+Comma dialog), `effect_dialog.rs` (generic effect/generator dialog with presets and live preview), `effects_menu.rs` (GoldWave-style Effect menu layout), `generate.rs` (placing generated audio: insert / replace selection / mix, or a new sound), `tts.rs` (Tools > Text to Speech), `number.rs` (accessible number field), `dialogs.rs` (small forms, keyboard help). |

## Building (Windows)

- **Always use `build.cmd`**, never bare `cargo`. It loads the **Visual Studio
  2022** environment (vcvars64) and puts cargo on PATH. The VS 18 Build Tools
  on this machine lack ATL, which Prism needs. `build.cmd` also sets
  `CMAKE_GENERATOR=Visual Studio 17 2022`.
  - `build.cmd build` — debug (`target\debug\fastedit.exe`)
  - `build.cmd build --release` — the exe to share (`target\release\fastedit.exe`)
  - `build.cmd test --workspace`
- **Static C runtime** (`+crt-static` in `.cargo/config.toml`): the exe depends
  only on DLLs that ship with Windows. A single exe is the whole app.
  After changing rustflags or CRT settings run `build.cmd clean -p wxdragon-sys`
  (and `-p prism-sys`) — cargo does not rerun their build scripts on a
  rustflags change, and stale `/MD` objects cause LNK2038 RuntimeLibrary
  mismatches.
- `cargo test` does **not** rebuild `fastedit.exe`. After app changes, run
  `build.cmd build` (and `--release` when the user is testing the release exe)
  before saying anything is ready. Check the exe timestamp.
- The app is a GUI-subsystem exe in every build (no console).

## Building (macOS)

- `./build-mac.sh` builds release and assembles `target/release/FastEdit.app`
  (Info.plist, ad-hoc codesign). `--debug` and `--universal` also available.
  Plain `cargo build` / `cargo test --workspace` work too.
- Don't put Windows-only settings in `.cargo/config.toml` `[env]` (it can't be
  scoped per target): the VS CMake generator lives in `build.cmd` for that
  reason.

## Rules learned the hard way

- **Speech goes through Prism only.** No hand-written screen reader backends
  (NVDA/JAWS/SAPI/UIA/Speech Dispatcher/VoiceOver code). `fastedit-speech`
  wraps `prismer`.
- **Every routine announcement needs its own Settings toggle** (Speech tab,
  persisted in `settings.ini`), **default off** unless the user asked to hear
  it. Examples: speak on stop, speak marker nudges, say "Paused". Explicit
  info commands (number keys 1–6) don't need toggles. Adding a toggle means:
  `Settings` field + default + `load` + `save` + checkbox + read back on OK.
- **Accessibility of dialogs:** every control gets a visible label created
  just before it *and* `set_accessibility_label`. **Do not use spin controls**
  (`SpinCtrlDouble`): on Windows and macOS they're composite windows and the
  inner edit ends up unnamed. Use `number::NumberField` (plain edit; Up/Down
  step, PageUp/PageDown ×10, Ctrl+Up/Down a tenth of a step, Ctrl+Home/End
  the normal range's ends; typed values may go out to the hard limits; value
  spoken).
- **Effects come from FastPlay first.** Before writing an effect, check whether
  FastPlay (`C:\stuff\fastplay\src`) has one and port it faithfully. GoldWave
  (installed at `C:\Program Files\GoldWave`, manual and `Language\en.lang`) is
  the reference for menu layout, names and mnemonics.
- **Test real behaviour, not just unit tests.** Several "done" claims were
  wrong because only unit tests ran (playback crash after 8192 frames; keys
  that never reached the handler; a "stereo" echo that sounded mono with
  centred input). Tests should use realistic input (centred stereo, long
  playback), and say plainly what was and wasn't verified.

## Effects architecture

- `Effect` (static description: id, menu name, `params()`, `presets()`,
  `render()`, `create()`), `Processor` (runtime: `set_params`, `reset`,
  `process(pos, &mut [&mut [f32]])`, `latency()`).
- **Processors are realtime-safe:** no allocation, locking or blocking in
  `process`/`set_params`; allocate everything in `create` for the maximum
  parameter values. Parameters change live during preview, so smooth them.
- **Planar buffers, any channel count.** Mono must work; stereo-only effects
  treat channels 0/1 as the pair.
- `Render::InPlace` / `Tail(secs)` (echo, reverbs; tail mixed into what
  follows) / `Offline` (whole selection, e.g. Reverse; no preview).
- `latency()`: offline rendering primes and drops it so results stay aligned
  (Auto Gain lookahead, Reduce Vocals FFT). Preview just hears it late.
- **Two ranges per number param:** `ParamKind::Number { min, max }` is the
  normal range (arrow keys stop there); `.limits(lo, hi)` sets hard limits a
  typed value may reach, for extreme results. Processors must stay finite and
  in bounds anywhere within the hard limits (buffers sized for the hard max);
  `render.rs`'s `extremes` tests render every param at both hard limits and
  randomise live changes across them.
- `presets()`: each preset holds one value per param, in `params()` order. The
  dialog shows a Preset list first; editing a value by hand flips it to Custom.
- Effect ids are stable (they key the menu layout and remembered values).
  New effects must also be added to `app/src/effects_menu.rs`; its tests fail
  if an effect is missing or a menu mnemonic repeats.

## Tools menu (generators)

- Generators (`fastedit-dsp/src/generators.rs`: Tone, FM Synthesis) are
  `Effect`s with `is_generator() == true` whose processors write a signal and
  ignore their input. They reuse the effect dialog, which adds Length and,
  when a sound is open, Placement. Preview swaps the engine's source for
  silence of that length; closing the dialog calls `sync_engine()` to restore
  the sound. With no sound open the result becomes a new 44.1 kHz stereo sound.
- Text to Speech renders through Prism's `speak_to_memory` (OneCore and SAPI
  on Windows), via `Speech::synth_backends` / `synth_info` / `synthesize`.
  Prism's "No Speech" placeholder backend is hidden.
  `cargo run -p fastedit-speech --example synth` lists voices and renders a
  test sentence.

## Playback engine notes

- Commands: `Play { from, region, looping }`, `Region` (live marker changes
  while playing the selection), `Seek`, `Speed` (negative = reverse scan),
  `Pause`, `Stop`, `Source` (new audio after an edit), `Processor`/`Params`
  (effect preview).
- The callback catches panics: playback goes silent and the UI says
  "Playback stopped because of an internal error" instead of the app dying.
- App state is torn down in the frame's close handler (not at thread-local
  destruction), otherwise exit hangs ~1.6 s.

## Keyboard model (main window)

- **Every shortcut is editable** (Options > Keyboard Shortcuts, `keymap.rs` +
  `keymap_dialog.rs`), saved to `keys.ini` beside `settings.ini`. Commands
  have stable ids (`save`, `play1`, `scan_back`, `effect:<id>`,
  `tool:<id>`, `tts`...). Presets: **GoldWave** (default; GoldWave.exe's
  real defaults plus the user's own choices: Up/Down zoom, Space play/pause,
  1–6 speech info, Ctrl+Comma Settings) and **Sound Forge** (from the user's
  Sound Forge keyboard reference).
- All keys are dispatched from the frame's char hook via the keymap. Menu
  items show their keys in the label text ("Save (Ctrl+S)") but are **not**
  wx accelerators, so a remapped key never fires its old command. New
  commands go in `keymap::fixed()` (or appear automatically for effects and
  generators); menu items must register their label with
  `state::menu_label` so `relabel_menus` can add the keys.
- Hold-to-scan works for whatever key is bound: key-up of the same key ends
  it. `stop` passes the key through when nothing is playing (Escape).
- The Settings "Space and Enter keys" option just rebinds Space/Enter in the
  keymap.
- GoldWave defaults: F2/F3/F4 play keys 1–3 (modes set in Settings), F5/F6
  and J/L hold to scan, K normal play, F7 pause, F8/Escape stop, Space
  play/pause, `[`/`]` set markers, Shift+←/→ and Ctrl+Shift+←/→ nudge the
  markers, ←/→ move by step, ↑/↓ change step, Home/End go to the markers,
  Ctrl+Home/End to the ends, 1–6 speak info, F1 keyboard help (generated from
  the keymap).

Menus: File, Edit, Co&ntrol, View, Effe&cts, &Tools, Options, Help.

## Roadmap / not done

Linux build; checking the macOS app with VoiceOver; GPU waveform view for sighted collaborators;
applying effects off the UI thread; system clipboard; FastPlay convolution
and 3D audio (HRTF) ports; pitch/tempo; noise reduction; recording; multiple
files; Opus saving; effect preset saving.
