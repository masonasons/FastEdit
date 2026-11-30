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
| `fastedit-core` | `crates/fastedit-core` | Audio storage (piece table of immutable planar `f32` blocks, so cut/paste/undo are O(pieces)), `Document` (markers, cursor, undo), file I/O (Symphonia decode; WAV save via hound), time formatting. No UI or device deps. |
| `fastedit-dsp` | `crates/fastedit-dsp` | Effects. `Effect` / `Processor` traits in `lib.rs`, the registry and FastEdit's own effects in `effects.rs`, offline rendering in `render.rs`. |
| `fastedit-dsp::fastplay` | `crates/fastedit-dsp/src/fastplay/` | Rust ports of **FastPlay**'s effects (the user's own player, source at `C:\stuff\fastplay`): `reverb.rs` (Simple FDN reverb), `efx.rs` (Advanced/EFX "Room Reverb"), `basic.rs` (echo, EQ, compressor, Auto Gain, Reduce Vocals, stereo width), `dsp.rs` (shared helpers). |
| `fastedit-engine` | `crates/fastedit-engine` | Playback via cpal. UI thread → audio callback over a wait-free `rtrb` queue (`Cmd`); the callback never locks or allocates; retired objects come back through a garbage queue. `examples/play.rs` plays a file on the real device. |
| `fastedit-speech` | `crates/fastedit-speech` | Speech/braille through **Prism** (`prismer` crate, statically linked). |
| `fastedit` (app) | `app` | wxDragon (wxWidgets) UI. `state.rs` (App state, menus, transport, editing), `keys.rs` (keyboard model + menu dispatch), `settings.rs` (Settings model, ini persistence, Ctrl+Comma dialog), `effect_dialog.rs` (generic effect dialog with presets and live preview), `effects_menu.rs` (GoldWave-style Effect menu layout), `number.rs` (accessible number field), `dialogs.rs` (small forms, keyboard help). |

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
  step, PageUp/PageDown ×10, value spoken).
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
- `presets()`: each preset holds one value per param, in `params()` order. The
  dialog shows a Preset list first; editing a value by hand flips it to Custom.
- Effect ids are stable (they key the menu layout and remembered values).
  New effects must also be added to `app/src/effects_menu.rs`; its tests fail
  if an effect is missing or a menu mnemonic repeats.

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

F2/F3/F4 play keys 1–3 (configurable in Settings), F5/F6 and J/L hold to
scan, K normal play, F7 pause, F8/Escape stop, Space pause/resume (plays from
cursor when stopped), `[`/`]` set markers, Shift+←/→ nudge start marker,
Ctrl+Shift+←/→ nudge finish marker, ←/→ move by zoom step, ↑/↓ change zoom
step, Ctrl+←/→ jump to markers, Home/End, 1–6 speak info, Ctrl+Comma Settings,
F1 keyboard help. Menus: File, Edit, Co&ntrol, View, Effe&cts, Options, Help.

## Roadmap / not done

Linux build; checking the macOS app with VoiceOver; GPU waveform view for sighted collaborators;
applying effects off the UI thread; system clipboard; FastPlay convolution
and 3D audio (HRTF) ports; pitch/tempo; noise reduction; recording; multiple
files; saving FLAC/MP3; keyboard remapping; effect preset saving.
