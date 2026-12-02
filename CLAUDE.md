# FastEdit

A fast, **blind-first**, single-track audio editor in the spirit of GoldWave.
Keyboard-driven, every action announced through the user's screen reader,
native accessible dialogs. Cross-platform with no second-class OS: Windows
(WASAPI shared), macOS (CoreAudio), Linux (PipeWire). Windows is built and
tested; macOS builds and launches as an app bundle (VoiceOver use not yet
checked); Linux (Fedora) builds and passes the tests (Orca use not yet
checked).

## Workspace layout

| Crate | Path | What it is |
|---|---|---|
| `fastedit-core` | `crates/fastedit-core` | Audio storage (piece table of immutable planar `f32` blocks, so cut/paste/undo are O(pieces)), `Document` (markers, cursor, undo), file I/O (Symphonia decode with gapless on; save via `io::save(path, audio, SaveFormat)`: WAV via hound, FLAC via flacenc, MP3 via LAME (`mp3lame-encoder`, statically linked, LGPL), Ogg Vorbis via `vorbis_rs`; encoders in `encode.rs` stream in blocks), time formatting. No UI or device deps. |
| `fastedit-dsp` | `crates/fastedit-dsp` | Effects. `Effect` / `Processor` traits in `lib.rs`, the registry and FastEdit's own effects in `effects.rs`, offline rendering in `render.rs`. |
| `fastedit-dsp::fastplay` | `crates/fastedit-dsp/src/fastplay/` | Rust ports of **FastPlay**'s effects (the user's own player, source at `C:\stuff\fastplay`): `reverb.rs` (Simple FDN reverb), `efx.rs` (Advanced/EFX "Room Reverb"), `basic.rs` (echo, EQ, compressor, Auto Gain, Reduce Vocals, stereo width), `dsp.rs` (shared helpers). |
| `fastedit-engine` | `crates/fastedit-engine` | Playback via cpal. UI thread → audio callback over a wait-free `rtrb` queue (`Cmd`); the callback never locks or allocates; retired objects come back through a garbage queue. `examples/play.rs` plays a file on the real device. |
| `fastedit-speech` | `crates/fastedit-speech` | Speech/braille through **Prism** (`prismer` crate, statically linked). |
| `fastedit` (app) | `app` | wxDragon (wxWidgets) UI. `state.rs` (App state, menus, transport, editing), `keys.rs` (keyboard model + menu dispatch), `settings.rs` (Settings model, ini persistence, Ctrl+Comma dialog), `effect_dialog.rs` (generic effect/generator dialog with presets and live preview), `effects_menu.rs` (GoldWave-style Effect menu layout), `generate.rs` (placing generated audio: insert / replace selection / mix, or a new sound), `tts.rs` (Tools > Text to Speech), `number.rs` (accessible number field), `dialogs.rs` (small forms, keyboard help). `build.rs` embeds the commit and, on Windows, the manifest and version resource (shipfitter). |
| `xtask` | `xtask` | Packaging and release tasks, `cargo xtask package` / `keygen` / `verify` (accessware's **shipfitter**). See "Packaging and releases". |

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
- `--dist` + `MACOS_SIGN_IDENTITY` + notary credentials (see README) signs
  with Developer ID / hardened runtime, notarizes and staples the zip and dmg.
  CI does this from repo secrets on every push to main.
- **Keep `com.apple.security.automation.apple-events`** in
  `app/macos/FastEdit.entitlements` and `NSAppleEventsUsageDescription` in the
  Info.plist: Prism speaks to VoiceOver via Apple Events, which the hardened
  runtime blocks without them (speech would silently fail in signed builds).
- Don't put Windows-only settings in `.cargo/config.toml` `[env]` (it can't be
  scoped per target): the VS CMake generator lives in `build.cmd` for that
  reason.

## Building (Linux)

- Plain `cargo build` / `cargo build --release` / `cargo test --workspace`.
  System packages are listed in README.md (Fedora and Debian names). A
  missing `-devel` package shows up only at the final link as
  `cannot find -lSM` etc. (wxWidgets links SM, ICE, jpeg, expat, tiff).
- libstdc++ doesn't pull in headers transitively the way MSVC/libc++ do:
  `stretch_shim.cpp` includes `<cstring>` for the vendored Signalsmith code.
- Prism picks Orca (Speech Dispatcher also available). It has no
  `speak_to_memory` backend on Linux, so Text to Speech lists no voices.
- The release link prints a `-Wstringop-overflow` warning from Prism's
  bundled fmt under LTO: a GCC false positive, ignore it.

## Packaging and releases

- `cargo xtask package` (Windows: `build.cmd xtask package`; the alias is in
  `.cargo/config.toml`) builds release and writes the ship-shape updater's
  asset for this platform into `dist/` (wiped first): `FastEdit.zip`
  (`fastedit.exe` at the root), `FastEdit.tar.gz` (`fastedit`), or on macOS
  runs `./build-mac.sh --dist` and renames its dmg to `FastEdit.dmg` (the
  `FastEdit-macos-<arch>.zip` stays as an extra download). ship-shape's
  `app_name` must be `"FastEdit"` to find them.
- Signing: with `MINISIGN_KEY` (secret key file contents) and
  `MINISIGN_PASSWORD` set, each asset gets `{asset}.minisig`; unset means
  unsigned, quietly; a wrong key or password fails the build. CI reads them
  from repo secrets of the same names. `cargo xtask keygen <dir>` makes
  `fastedit.key` / `.pub` / `.password` (refuses to overwrite); never commit
  the key or password. `cargo xtask verify <file> <pub>` checks a signature.
- `app/build.rs` sets `FASTEDIT_COMMIT_HASH` (full, or `unknown` without
  Git), `FASTEDIT_SHORT_HASH` (7 chars) and `FASTEDIT_IS_DEV` for `env!`,
  watching only Git files that exist (shipfitter's own `embed_commit_info`
  watches a missing `.git/packed-refs` here, which rebuilt the app every
  time). On Windows it embeds the manifest (Common Controls v6, PerMonitorV2,
  UTF-8 code page, long paths, segment heap) and the version resource via
  shipfitter's `windows-resources`; a failure there fails the build.
- The `latest` release notes are ship-shape Dev-channel format: one
  `- <7-char hash> <subject>` line per commit, newest first. Any other line
  must not start with `- `.
- **Updater** (`app/src/updates.rs`, accessware's **ship-shape**): Help >
  Check for Updates, plus a background check at startup (Settings > Updates:
  on by default; channel Development = the `latest` pre-release compared by
  commit, or Stable = version tags). The minisign **public** key is in
  `updates.rs`; the secret key and password live outside the repo
  (`%USERPROFILE%\.fastedit-signing`) and in the `MINISIGN_KEY` /
  `MINISIGN_PASSWORD` repo secrets. Replacing the key means old builds can't
  verify new releases. ship-shape force-quits 15 s after asking the app to
  close, so unsaved sounds are asked about *before* the update is offered;
  the close handler then skips its prompts (`updates::installing()`).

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
- **Never drive the user's desktop.** Don't launch the GUI, send keystrokes
  (SendKeys/AppActivate) or run UI-automation scripts on their machine: they
  use it with a screen reader while you work. Put logic where unit tests can
  reach it (e.g. selection maths in `fastedit-core`'s `Document`), and ask the
  user to try anything that needs the running app.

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
- **Your presets** (`app/src/presets.rs`, tested): Add Preset / Remove
  Preset in every effect and generator dialog. One text file each,
  `<config>/Presets/<effect id>/<name>.fepreset` (`effect =`, `name =`, then
  `param id = value`), so they can be shared; any `.fepreset` under
  `Presets` (one folder deep) is offered to the effect it names. The
  Presets list is a sorted list box (multi-letter type-ahead, like the
  shortcuts list) placed after the settings, with Add / Remove right after
  it; entries are matched by text, not position ("(yours)" if a name
  clashes with a built-in). Focus opens on the first setting. Settings >
  Behavior "Put the Presets list first in effect dialogs" (off by
  default) moves the list and its buttons before the settings and focuses
  it.
- Settings > Behavior holds: stop moves the cursor, stop resets varispeed
  (off by default), Space/Enter mode, unselected channels during playback,
  seek audio and its options, presets first.
- Sound Forge extend-selection keys while playing extend exactly as when
  stopped and don't retarget playback (`extend_by` clears `play_sel`).
- Last-used values persist in `<config>/effects.ini` (`effect.param =
  value`). Settings > Editing "Effects open with the settings you last used"
  (on by default; off = defaults). Reopen Last Effect always uses the last
  applied values.
- `ParamSpec::shown_when(fn(&[f32]) -> bool)`: the dialog shows a control
  (and its label) only when that's true for the current values; hidden
  controls are skipped by Tab (e.g. Time's Semitones only in Rate mode).
- `Render::Offline` effects (Time, Pitch, Reverse) get
  `offline(input, params, rate)` and may change the selection's length. Their
  F4 preview renders the first 20 s of the selection, plays it looped, and
  re-renders 350 ms after a setting changes.
- Time and Pitch (`timepitch.rs`): Rate (Kaiser-windowed sinc resampler),
  Windowed (Rust port of Sonic from FastPlay's deps), Signalsmith Stretch
  (vendored C++ from FastPlay, built via `cc` + `cpp/stretch_shim.cpp`, set up
  like FastPlay's `tempo_processor.cpp`). Engine settings are appended params
  shown per mode: resampling quality; Sonic pitch range and thorough search;
  Signalsmith Default/Cheaper/Custom (block, interval), and for Pitch
  preserve formants, formant shift and tonality limit. Defaults are
  bit-identical to the original output (tested by stored hashes).
- Sliding Stretch (`timepitch.rs` `SlidingStretch`, Audacity's): tempo
  change % and pitch shift (semitones) each glide from an initial to a
  final value across the selection, plus preserve formants. Signalsmith
  Stretch with speed and transpose set every 1024-frame block
  (`signalsmith::stretch_sliding` / `sliding_plan`). Lives with Pitch and
  Time in the Effects menu's "Time and Pitch" submenu (T): no top-level
  letter was free for it.
- Applying an effect (any `replace_range`) leaves the cursor at the start
  of the processed part.
- Shape Volume (`effects.rs`, Effect > Volume, H): GoldWave's drawn
  envelope as numbers: start / middle / end volume (%), where the middle
  is, how long it holds, fade curve (`shape_gain`, tested; 2 ms smoothing).
- Edit > Crossfade (GoldWave's; `Document::crossfade_result` / `crossfade`,
  `CrossfadeOptions`, `FadeCurve`, tested): duration, clipboard after or
  before the selection, curve (None / Linear / Equal power / Logarithmic);
  the result replaces the selection. Dialog previews the overlap with
  pre-roll either side, looping, re-rendered 300 ms after a change.
- Effects > Time and Pitch > Playback Rate and Resample are commands, not
  effects (`effects_menu` accepts `cmd:` ids). Resample uses the Kaiser
  sinc at Best (`fastedit_dsp::resample_to`) and `Document::resampled`
  keeps markers/loop at the same times; Playback Rate just relabels the
  rate (`set_playback_rate`). Both whole-sound and undoable.
- Mix: offset in seconds or samples (two fields, one shown); the F4
  preview starts a pre-roll before the mix point, loops, and re-renders
  300 ms after any setting changes.
- Doppler (`doppler.rs`, Effect menu D): an accessible replacement for
  GoldWave's drawn pitch curve (FastPlay has none). Offline. "Passing by"
  models a source on a straight line (speed km/h, closest distance, when
  closest as % of the selection, direction, stereo movement, louder when
  closer; exact emission-time Newton solve, length kept). "Speed change"
  glides speed (pitch + tempo) from a start to an end % (even / smooth /
  exponential; length changes). Both read through a band-limited
  windowed-sinc whose cutoff follows the speed (no aliasing when raised).
- Trim Silence (`effects.rs`, GoldWave's: Leading/Trailing/Both,
  threshold dB, silence to keep) is an Offline effect shown in the **Edit**
  menu (Ctrl+Backspace) via `effects_menu::ELSEWHERE`. If nothing is above
  the threshold it leaves the audio alone.
- Edit > Mix (Ctrl+M) is a dialog (`dialogs::mix`): at cursor or start
  marker plus an offset, clipboard volume, invert, trim/loop to fit the
  selection, F4 preview. The maths is `Document::mix_result` / `mix` with
  `MixOptions` (unit-tested).
- Effect ids are stable (they key the menu layout and remembered values).
  New effects must also be added to `app/src/effects_menu.rs`; its tests fail
  if an effect is missing or a menu mnemonic repeats.

## Long jobs: progress, pause, cancel

- `fastedit_core::Progress` (shared handle): workers call `set_stage`,
  `set_total`, `add_done` and `check()` (returns `Err(Cancelled)` once
  cancelled; sleeps while paused). `Progress::none()` for callers that don't
  care.
- `io::load_with`, `io::save_with` (a cancelled save deletes its temp file
  and never touches the destination), `fastedit_dsp::apply_with`,
  `generate_with`, and `Effect::offline_progress` (Time, Pitch, Reverse, Trim
  Silence report real progress).
- App: `progress::run(title, |p| ...)` runs the job on a worker thread; if it
  takes over 250 ms a dialog appears (status line with stage and percent,
  progress bar, Pause/Resume, Cancel; Escape/close cancels). Workers must not
  touch `App` state (it's UI-thread only); hand them owned clones (`Audio`
  is cheap to clone). Text to Speech isn't wrapped: Prism synthesis needs
  the UI thread's speech context and can't be cancelled mid-call.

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

- The Keyboard Shortcuts dialog is a tree (`keymap_dialog::CommandTree`): a
  collapsed branch per category, commands as leaves ("Name: keys"), both
  sorted. **wxTreeCtrl is only native on Windows**; on GTK and macOS it's
  drawn by wx and invisible to Orca / VoiceOver, so there it's a
  wxDataViewTreeCtrl (GtkTreeView / NSOutlineView). Use native controls
  (or DataView off Windows) for anything a screen reader must read.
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
  Ctrl+Home/End to the ends, 1–6 speak info, Ctrl+R repeat last effect,
  Ctrl+Shift+R reopen last effect, F1 keyboard help (generated from the
  keymap).
- Sound Forge preset also has its selection/movement keys from forge.txt:
  Page Up/Down (×10 steps, Ctrl ×100), samples (Ctrl+Alt+arrows, number pad
  ±), Shift+arrows/Page keys extend the selection from the cursor,
  Ctrl+Shift+Home/End select to the ends, `;`/`'` halve/double, Shift+,/.
  shift the selection, S or / toggles it, Num5 other end, F3/Shift+F3
  varispeed, K pause, Ctrl+Shift+K pre-roll. Selection maths lives in
  `Document` (`extend_selection` etc.) with unit tests.
- Number-pad navigation keys (Num Lock off) are normalised to the ordinary
  keys (`keymap::normalize_key`); number-pad 5 "Begin" acts as Num5.
- Saved `keys.ini` files list every command that existed when saved; on load,
  commands missing from the file get their preset keys if those keys are
  still free (so new commands work for existing users).

Menus: File, Edit, Co&ntrol, View, Effe&cts, &Tools, Options, &Window, Help.

## Multiple open sounds

- `App.doc` is the **current** sound; the others wait in `App.sounds`
  (`docs::DocList`, pure logic with unit tests: order, wrap-around, closing
  with neighbour selection, "take.wav (2)" names, Window menu labels).
  Store/Recall and Toggle Selection memories travel with each sound; zoom,
  varispeed, the clipboard and Repeat Last Effect are app-wide.
- Open (multi-select), New, Paste as New Sound (Ctrl+P GoldWave / Ctrl+E
  Sound Forge), generators/TTS with nothing open and command-line files all
  *add* a sound. Next/previous: Ctrl+Tab / Ctrl+F6 (Shift for previous);
  "switch to sound N" commands are unbound by default. Close (Ctrl+F4) asks
  about the current one; Close All (Ctrl+Shift+F4 GoldWave) and Exit ask
  about each modified one.
- Any change of current sound goes through `leave_current()` (stops
  playback/scan, resets speed, drops a preview processor) and then
  `sync_engine()`, which gives the engine an empty sound when none is open.
- Window menu: Next/Previous, then check items at `ids::SOUND_BASE + i`
  (current one checked), rebuilt from `refresh()` only when labels change.

## Channel selection

- `fastedit_core::ChannelMask` (u64 bitset; `normalized(n)` drops bits past
  the channel count and treats empty as all). Each `Document` keeps one;
  Tab / Shift+Tab (both presets, Sound Forge's behaviour) step all → 1 → 2 →
  … → all; Edit > Channels > Select Channels is GoldWave's Channel Selector
  (checkboxes, All, Left/Right for surround).
- Edits act on the selected channels only through `Document::splice`:
  unselected channels keep their audio; if a length changes, what follows
  moves in the selected channels only and the shorter channels are padded
  with silence at the end (GoldWave). `copy` gives just the selected
  channels (one → mono); `conform` lays a clip into the selected channels;
  `replace_range` (effects, generators) takes full-channel audio and uses
  only the selected channels; `mix_result` only adds into them.
- Engine `set_channels(mask, ChannelPlayback)`: effect previews put the
  unselected channels back dry after the processor; playback mutes
  unselected channels (default, as the user wants: you hear only what's
  selected), plays all, or solos the selection (Settings > Playback). Offline previews use `Document::keep_unselected`.

## Seek audio

- Settings > Playback "Hear the audio when moving while stopped" (Slash in
  GoldWave, Shift+Slash in Sound Forge, where Slash toggles the selection):
  a short piece at the new position, or scrub (the passage, sped up to
  cover it in about the set time, 1–16×, backwards when moving back;
  `state::scrub_plan`, tested). `App.seek_preview` marks it so the
  transport still counts as stopped (`play_state()`); backward scrubs stop
  on a deadline from the 40 ms tick.
- "Also when moving the start and finish markers" (off by default; needs
  seek audio on): marker nudges, `[`/`]`, marker-to commands and Sound
  Forge's selection extending go through `marker_preview`. For the finish
  marker the short piece ends at the marker.
- Seek / marker audio plays nothing when nothing moved (a marker blocked
  by the other, the cursor at an end), so a repeated piece isn't mistaken
  for a tiny step.
- Speech > Time format "Follow the zoom step": samples while the zoom
  step is in samples, clock time otherwise (`TimeFormat::FollowZoom`,
  resolved by `App::time_format()`; use that, not `settings.time_format`).
- Go To and Set Markers have "Positions in: Time / Samples"
  (`dialogs::parse_position` / `format_position`).
- Set Markers has "Positions in: Time / Samples" (GoldWave's time/sample
  based range; starts in samples when the time format is Samples) and
  converts the fields on switching (`dialogs::parse_position` /
  `format_position`, tested).
- Mix dialog has "Original audio volume (dB)" (`MixOptions::original_gain`,
  applied under the mixed part, selected channels only) and ducking
  (`MixOptions::duck`, `Duck { threshold, depth }`): where the clipboard at
  its mix volume is above the threshold the original drops by "Duck by"
  dB, 10 ms down, 150 ms hold, 300 ms back up (`duck_gains`, tested).

## Loop points

- `fastedit_core::loops` (tested): WAV `smpl` chunk (first loop; end
  inclusive in the file) and FLAC `LOOPSTART`/`LOOPLENGTH` (or `LOOPEND`)
  Vorbis comments. Read on open (`loops::read`); written by
  `io::save_with_loop` (appends `smpl` / rewrites the FLAC metadata). MP3
  and Ogg saves don't carry them.
- `Document::loop_points` moves with edits before it (`shift_loop` in
  `splice` and `trim`), is part of undo snapshots, and `set_loop_points` is
  an undoable edit. Edit > Loop Points: Set to Selection, Select Loop,
  Remove (unbound commands `loop_set`/`loop_select`/`loop_remove`). Save
  Selection As keeps a loop that lies inside the selection.

## Menu ids

- Keep every id in `app/src/ids.rs` out of 4999..=5999 (wxWidgets' stock
  range: wxID_OPEN = 5000, wxID_NEW = 5002, wxID_SAVE = 5003...). wx gives
  items with stock ids the stock shortcuts, which is how effects once showed
  "Ctrl+O" in their labels. Effects start at 10000; a keymap test checks.

## macOS notes

- Don't title a menu "Window" there: wxWidgets takes it as the system
  Window menu and empties it whenever the menu bar is installed, so later
  removals of our items aborted (issue #2). The open-sounds menu is
  "Sounds" on macOS (`state::WINDOW_MENU_TITLE`).

## Roadmap / not done

Checking the Linux app with Orca and the macOS app with VoiceOver; Linux
Text to Speech voices; GPU waveform view for sighted collaborators;
system clipboard; FastPlay convolution
and 3D audio (HRTF) ports; noise reduction; recording; Opus saving; a stable (tagged) release for the updater's Stable channel.
