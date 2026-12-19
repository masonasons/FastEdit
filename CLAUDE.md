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
| `fastedit-core` | `crates/fastedit-core` | Audio storage (piece table of immutable planar `f32` blocks, so cut/paste/undo are O(pieces)), `Document` (markers, cursor, undo), file I/O (Symphonia decode with gapless on; save via `io::save(path, audio, SaveFormat)`: WAV via hound, FLAC via flacenc, MP3 via LAME (`mp3lame-encoder`, statically linked, LGPL), Ogg Vorbis via `vorbis_rs`, Ogg Opus via libopus in `opus.rs`; encoders in `encode.rs` stream in blocks), time formatting. No UI or device deps. |
| `fastedit-dsp` | `crates/fastedit-dsp` | Effects. `Effect` / `Processor` traits in `lib.rs`, the registry and FastEdit's own effects in `effects.rs`, offline rendering in `render.rs`. |
| `fastedit-dsp::fastplay` | `crates/fastedit-dsp/src/fastplay/` | Rust ports of **FastPlay**'s effects (the user's own player, source at `C:\stuff\fastplay`): `reverb.rs` (Simple FDN reverb), `efx.rs` (Advanced/EFX "Room Reverb"), `basic.rs` (echo, EQ, compressor, Auto Gain, Reduce Vocals, stereo width), `dsp.rs` (shared helpers). |
| `fastedit-engine` | `crates/fastedit-engine` | Playback via cpal. UI thread → audio callback over a wait-free `rtrb` queue (`Cmd`); the callback never locks or allocates; retired objects come back through a garbage queue. `examples/play.rs` plays a file on the real device. |
| `fastedit-speech` | `crates/fastedit-speech` | Speech/braille through **Prism** (`prismer` crate, statically linked). |
| `fastedit-plugins` | `crates/fastedit-plugins` | Hosting CLAP (clack-host), VST3 (vst3 crate) and, on macOS, Audio Unit effect plugins: scanning, `Plugin` (UI thread), `PluginProcessor` (a `fastedit_dsp::Processor`). No UI deps. See "Plugins". Test fixture plugin: `crates/fastedit-plugins/tests/fixtures/gain`. |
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
- **Keep `com.apple.security.cs.disable-library-validation`** there too:
  hosting CLAP/VST3 plugins loads other developers' libraries, which the
  hardened runtime's library validation refuses (every plugin would fail to
  load in signed builds).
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
  `process(pos, &mut [&mut [f32]])`, `latency()`, `stop()`: a no-op for
  built-ins; hosted plugins leave their processing state there, on the
  processing thread).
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
- **Effect dialogs are a parameter list** (`effect_dialog::show`): a
  "Settings" list of the visible params ("Delay: 120 ms"), a slider for the
  selected one (natural keys; one position per `step` of the normal range,
  so arrows move a step; its label follows the param) whose accessible
  value is the value in words (`set_accessibility_value`, set inside the
  slider event like FastRoute's MSAA annotation, so one value is read and
  nothing extra is spoken; Linux reads the position), and under it only the selected param's own field (NumberField /
  Choice / CheckBox) for exact or out-of-range values. Left/Right in the
  list step the selected param. The fields stay the source of truth (the
  30 ms timer feeds preview, presets/Custom and the list text). Helpers
  `value_text`, `slider_place`, `slider_value`, `step_value` are tested.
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
- Phaser (`effects.rs`, Effect menu P; neither FastPlay nor GoldWave has
  one): 2–12 first-order all-pass stages swept exponentially between the
  lowest and highest frequency by a cosine LFO (clamped under 0.45 × rate),
  feedback around the chain (±99% hard limit), per-channel LFO offset
  (stereo phase), dry/wet mix (50% = deepest notches); 6 presets; tested
  (moving dip on a steady tone, dry passthrough, bounded at the limits,
  stereo differs). It took &P, so the plugins submenu is "E&xternal
  Plugins".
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

## Opus (`fastedit-core/src/opus.rs`)

- libopus 1.5 from `opusic-sys` (bundled source, CMake, static everywhere;
  `audiopus_sys` was tried first but its old libopus CMakeLists needs
  CMake < 4). Symphonia reads Ogg and Matroska Opus streams but has no
  decoder, so `OpusDecoder` is a Symphonia `Decoder` registered with the
  default ones in `io::codecs()`: mono/stereo, multistream (mapping family
  1, Vorbis order to WAV order via `vorbis_channel_source`), OpusHead
  output gain.
- **Gapless is ours, not Symphonia's:** its Ogg reader trims by granule
  positions only and ignored both ends here, so the decoder drops the
  OpusHead pre-skip and `load_with` crops Ogg Opus to the last page's
  granule minus pre-skip (`ogg_opus_length`, scanning the last 128 KiB).
  Matroska/WebM keep their last-frame padding (Symphonia ignores
  DiscardPadding): about 13 ms of silence at the end.
- Saving: `SaveFormat::Opus { kbps }` (64/96/128/192 offered; per stereo
  pair above two channels), `.opus`. `write_opus`: 20 ms frames,
  constrained VBR, rates libopus doesn't take resampled to 48 kHz on the
  fly (`resample.rs`, the 64-tap Kaiser streaming resampler copied from
  `fastedit-record`'s macOS backend); more than two channels through
  libopus' surround encoder (family 1); pre-skip from
  `OPUS_GET_LOOKAHEAD`; the last packet's granule = pre-skip + exact
  length, so files reopen at the original length (tested). Pages via the
  `ogg` crate. No loop points in Opus files.
- Checked for real (`examples/load_check.rs`): ffmpeg-made .opus /
  44.1 kHz .ogg open at exactly their length; .webm/.mka open (13 ms long);
  real files (voice clips, music, a 51-minute recording) match ffprobe's
  duration less the pre-skip.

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

## Memory: RAM or disk cache

- Settings > Advanced "Keep sound data in" RAM (default) or a disk cache
  (GoldWave's storage option), plus the cache folder (blank =
  `storage::default_cache_dir()`; Browse). `settings::apply_storage` runs
  at startup and when it changes; already-loaded sounds stay where they are.
- `fastedit_core::storage` (tested, `tests/disk_cache.rs` in core and dsp):
  with the cache on, each new `Block` (over `MIN_DISK_BYTES`) is written
  once to its own file in this run's session folder and read through a
  read-only memory map, so the OS can drop its pages. Files go with their
  block (delete-on-close on Windows, unlinked after mapping on Unix);
  `shutdown()` in the close handler; `remove_stale` clears folders of runs
  that are gone (each holds a lock file). A failed write keeps the block
  in RAM and `take_error()` says why.
- Undo is the big RAM cost (a whole-sound effect keeps a full copy).
  Partial-channel edits, mix and crossfade work in chunks so they don't
  copy every channel. Build planar buffers with
  `(0..ch).map(|_| Vec::with_capacity(n))`, never `vec![Vec::with_capacity(n); ch]`
  (clone drops the capacity, so it regrows).
- The engine's prefetch thread touches the pages just ahead of (and
  behind) the play position so page faults on mapped audio don't land on
  the audio thread. `cargo run -p fastedit-dsp --example memtest` measures
  peak memory.

## Tools menu (generators)

- Generators (`fastedit-dsp/src/generators.rs`: Tone, FM Synthesis) are
  `Effect`s with `is_generator() == true` whose processors write a signal and
  ignore their input. They reuse the effect dialog, which adds Length and,
  when a sound is open, Placement. Preview swaps the engine's source for
  silence of that length; closing the dialog calls `sync_engine()` to restore
  the sound. With no sound open the result becomes a new 44.1 kHz stereo sound.
- FM Synthesis (`fm_synth`) is 4-operator, DX-style: 8 classic algorithms
  (stacks, pairs, one-to-three, additive), per operator ratio or fixed Hz,
  level, ADSR; feedback on operator 4; 11 presets.
- Tools > DTMF Tones (`app/src/dtmf.rs`, synthesis `fastedit_dsp::dtmf`,
  tested): its own Form dialog (digits text, tone and gap length, volume,
  Placement), since effect params can't hold text. Spaces, dashes,
  brackets, `+` are ignored; a comma pauses a second; other characters are
  refused. F4 previews once.
- Text to Speech renders through Prism's `speak_to_memory` (OneCore and SAPI
  on Windows), via `Speech::synth_backends` / `synth_info` / `synthesize`.
  Prism's "No Speech" placeholder backend is hidden.
  `cargo run -p fastedit-speech --example synth` lists voices and renders a
  test sentence.

## Plugins (`fastedit-plugins`)

Ported from FastRoute's `src/plugins` (`C:\git\FastRoute`): same call
sequences and fixes (modules never unloaded; instruments left out of scans;
a block the plugin fails passes through unchanged; VST3 halves connected
directly; program-change params hidden). Pinned `clack-host`/
`clack-extensions` 0.2.0 and `vst3` 0.3.0.

- **Scanning:** `default_folders()` (standard CLAP/VST3 folders + `CLAP_PATH`)
  plus the user's, `find_modules`, and `scan(folders, &mut cache, scanner,
  progress) -> ScanReport`. Loading runs plugin code, so the app's scanner is
  `|p| scan_in_child(p, timeout)`: it runs `fastedit --scan-plugin <path>`
  (`SCAN_ARG`), whose `main` must call `scan_child_main(path)` before any UI
  and exit with its code; the result is one marked JSON line on stdout. A
  hang is killed at the timeout; a crash is reported. `ScanCache`
  (`load_cache`/`save_cache`, JSON, keyed by path + library mtime + size)
  keeps failures too, so a bad module isn't reloaded until it changes.
  `PluginDesc` (format, id = CLAP id, VST3 class id hex or AU codes, name, vendor,
  version, path, is_effect, features) is what to store to find a plugin again.
- **`Plugin` is UI-thread only** (not `Send`): `load(desc, rate, max_block,
  channels)`, `params()`, `value`/`set_value`, `value_text`/`text_to_value`
  (show and speak the plugin's own text), `latency`/`tail` (as of the last
  activation), `save_state`/`load_state`, editor (`has_editor`,
  `open_editor(ParentWindow::Win32/Cocoa/X11)`, `close_editor`; Windows is the
  checked path, VST3 on Linux says not supported), and **`poll()` every tick**
  (CLAP main-thread callbacks; reports params the plugin changed, restart
  requests, editor resizes).
- **Values:** CLAP and AU plain values (`ParamInfo` min/max/default in the
  plugin's units), VST3 normalised 0–1. `ParamInfo::steps`/`is_enum` mark choices.
- **`processor(ProcessMode::Realtime | Offline)`** activates and returns a
  `PluginProcessor` (`Send`, realtime-safe `Processor`); one at a time
  (`Error::InUse` until the last is dropped). `set_value` reaches it through
  an rtrb queue at its next block. It starts processing on its first block
  and **stops in `Processor::stop()`** on the processing thread: the engine
  calls `stop()` before retiring a replaced preview processor, and
  `fastedit_dsp::apply_processor(proc, audio, range, tail_frames, progress)`
  (offline render with latency compensation and tail, like `apply_with`)
  calls it at the end. Then drop it anywhere; the `Plugin` deactivates on its
  next call. Drop processors before their `Plugin` (wait for the engine's
  garbage queue): a plugin dropped with its processor out is leaked, not
  destroyed under it.
- Channels: 0/1 are the pair (mono material feeds a stereo plugin on both
  sides and averages the output; a mono plugin gets stereo mixed down),
  2.. pass through delayed by the latency.
- Tests (`tests/plugins.rs`) build the fixture (a CLAP + VST3 gain in one
  cdylib) with a nested `cargo build` into `target/tmp/plugin-fixture`, copy
  it to `Gain.clap`/`Gain.vst3`/`Bundle.vst3`, and load, play, change
  params mid-stream, save/load state, render offline and scan (in-process
  and in a child process) for real.
- **CLAP presets** (`src/clap_presets.rs`, tested; feature
  `preset-discovery`): `Plugin::presets` asks the module's
  `clap_preset_discovery_factory` (same `PluginEntry` the plugin came from)
  on the UI thread: each provider is created, declares file types and
  locations to our indexer, gets `get_metadata` once for a plugin-internal
  location and once per file in a file location (a folder is walked up to
  6 deep, sorted, files whose extension a file type declared; every file
  if none), then is destroyed. Kept: presets naming this plugin's CLAP id,
  or naming none when the module holds one plugin. Category = location
  name (only when presets came from more than one location) / subfolder /
  file name (a file holding several); nameless ones take the file name.
  Capped (`Limits`: 5000 presets, 10 000 files, 50 000 folder entries,
  8 s). Loading is `preset-load` `from_location` (only offered when the
  plugin has it); the host's `on_error` makes it fail with the plugin's
  message; then every param is reported changed. `Plugin::load_preset`
  then runs 8 × 512 silent frames when no processor is out (`absorb`):
  Surge XT applies a loaded patch on its audio thread after ~600 frames.
  Fixture: built-in Quiet/Loud/Late/Broken and `.fegain` files in "Gain
  Presets" beside the module. Real plugins: Surge XT Effects has no
  discovery factory (0 presets); the Surge XT synth (not loadable from the
  app, it's an instrument) lists 3560 file presets in ~1 s (3.7 s cold)
  and loads them; its values update over the next few polls (rescan).
- **`fastedit_plugins::shutdown()`** at exit (the frame's close handler,
  and the scan child) calls each module's `ExitDll` / `ModuleExit` /
  `bundleExit` and CLAP `deinit`. Without it Native Instruments' Raum
  crashed the process on exit (access violation after `main` returned).
- `cargo run -p fastedit-plugins --example try_plugin -- <module>...` loads
  real plugins headless (scan child, params with their text, set/parse a
  value, state, offline render, shutdown). Checked on Windows: Surge XT
  Effects (CLAP and VST3), NI Raum, Solid EQ, Solid Dynamics. NI's
  `text_to_value` returns wrong values ("-17.9 dB" → 0.0), hence the
  cross-check in the dialog.

### Audio Units (macOS)

- `src/au/`: `mod.rs` is plain logic built and tested on every OS (ids,
  pseudo paths, name/version/unit text, parameter classification,
  `.aupreset` key matching); `host.rs` (plugin + processor), `cocoa.rs`
  (editor view), `ffi.rs` (hand-written AudioToolbox / CoreFoundation /
  objc runtime declarations, no new crates) are `cfg(target_os = "macos")`.
  Elsewhere `Inner::Au` doesn't exist and `Plugin::load` says NotSupported.
- **Scanning:** effects (`aufx`) and music effects (`aumf`) only. They're
  components, not files, so `default_folders()` on macOS adds the pseudo
  folder `AU_FOLDER` = "Audio Units", which `find_modules` expands (listing
  the system registry in process, no plugin code) into one pseudo module
  per component, `Audio Units/aufx:dely:appl/Apple: AUDelay`. Each is scanned
  like any module: `scan_in_child` runs the child with that path, which opens
  the component (`AudioComponentInstanceNew`, stereo/mono float formats,
  `AudioUnitInitialize`) and returns the desc. The cache stamp is the
  component's version (size 0). The app needed no changes: it goes through
  `default_folders()`; menu labels read "Name (AU)", commands
  `plugin:au:aufx:dely:appl`, state files `au_aufx_dely_appl.state`.
- **Ids:** `type:subtype:manufacturer` four-char codes; a code that isn't
  plain letters/digits/`_`/`-` is written `0x` + 8 hex digits (so ids never
  hold spaces, colons or `=`). Name/vendor from "Manufacturer: Name";
  version `0xMMMMmmbb` → "M.m.b". Features "Effect"/"Music Effect" (+"AUv3").
- **Plugin:** one `AudioUnit` serves both threads. Stream formats are set
  (non-interleaved f32 at the material's rate; stereo, or mono for mono
  material, else the nearest combination it takes), `MaximumFramesPerSlice`
  = max_block, and it's initialised at load and stays so; `processor()`
  sets `OfflineRender`, resets, reads `Latency`/`TailTime` (seconds; over
  an hour = infinite) and installs the render callback, which reads the
  processor's boxed input buffers. Values are the unit's plain values;
  `set_value` goes through the processor's queue (applied with
  `AudioUnitSetParameter` at its next block) or straight to the unit when
  none exists, and the plugin's own view is told at the next `poll`
  (`AUParameterListenerNotify`, our listener as sender). Params: indexed →
  steps + `is_enum` with `ParameterValueStrings`; boolean → one step;
  read-only = readable-not-writable or meter; clumps → group. Text:
  value strings, `ParameterStringFromValue`/`ValueFromString` when the
  param says it has strings, else number + unit. Plugin-made changes come
  from an `AUEventListener` on the main run loop (common modes, so modal
  dialogs get them); a property listener flags parameter-list and latency
  changes. State = `ClassInfo` as a binary plist.
- **Presets:** factory (`FactoryPresets` → `BuiltinPreset::Au { number }`,
  loaded with `PresentPreset`, falling back to `CurrentPreset`);
  `.aupreset` files in `~/Library/Audio/Presets/<vendor>/<name>` and
  `/Library/Audio/Presets/...` (and `extra`), matched by their
  `type`/`subtype`/`manufacturer` numbers and loaded via `ClassInfo`;
  `save_preset` writes an XML `.aupreset` (ClassInfo + `name`) to the
  user folder (`user_preset_folder`).
- **Editor:** `kAudioUnitProperty_CocoaUI` only (the view factory class from
  its bundle, `uiViewForAudioUnit:withSize:`, added to the given NSView);
  Apple's generic view is not used. AUv3 extensions run through the v2
  bridge, so they process but show no editor (no `requestViewController`),
  and ones flagged as needing asynchronous instantiation fail to scan.
- **Verified:** only that it type-checks for `aarch64-apple-darwin` and
  `x86_64-apple-darwin` (and clippy) via a scratch crate that compiles the
  plugins crate against a stub `fastedit-dsp` (the real one's C++ build
  can't target macOS from Windows); the pure logic is unit-tested on
  Windows. **Never run on a Mac.** To try it there: `cargo test -p
  fastedit-plugins` (a scan test expects Apple's AUDelay to be listed), then
  `cargo run -p fastedit-plugins --example try_plugin -- "Audio Units/aufx:dely:appl"`
  (AUDelay), `.../aufx:mrev:appl` (AUMatrixReverb), `.../aufx:nbeq:appl`
  (AUNBandEQ), or `"Audio Units"` for every effect: check params and their
  text, a factory preset, state, the `.aupreset` round trip and that the
  render changed the sound. Then in the app: Scan for Plugins, an AU's
  dialog with VoiceOver, preview, apply, a third-party AU's own window.

### Plugins in the app

- `app/src/plugins.rs` (tested): the list (`plugins::list()`, from
  `<config>/plugins.json`, sorted by name, each format+id once), Effects >
  Plugins (Scan for Plugins = new/changed modules, Rescan All = forget the
  cache incl. failures; then the plugins at `ids::PLUGIN_BASE + i`, swapped
  in place after a scan like the Window menu), keymap commands
  `plugin:<clap|vst3>:<id>` (category Plugins; keys for plugins that are
  missing are kept in `keys.ini`), remembered state per plugin in
  `<config>/PluginStates/<format>_<id>.state`. Scans run modules in child
  processes (`main` handles `--scan-plugin` before wx), 30 s timeout,
  progress dialog with cancel; new failures are listed in a text dialog.
- Settings > Plugins: your extra folders (list + Add / Remove; standard
  folders listed as "(standard)" and not removable; changing them rescans),
  and "Plugin effects open with" FastEdit's parameter list (default) or the
  plugin's own window.
- `app/src/plugin_dialog.rs` (helpers tested): Parameters list ("Name:
  plugin's text", hidden / read-only / bypass params left out), slider for
  the selected one (100 positions, or one per step; accessible value = the
  plugin's text, set in the slider event like the effect dialog), an edit
  box (Enter or leaving it applies; numbers go through the plugin's parser
  *and* `find_value`, a monotonic search of its text, whichever reads
  closer; option names match too), Left/Right in the list step and speak.
  Plugin Window (Windows/macOS only: `get_handle()` as HWND/NSView; Linux
  says not yet) is a nested modal dialog with Back / Preview / Stop / Apply
  / Cancel Effect; with the Window setting it opens by itself via a
  one-shot timer. A 30 ms timer polls the plugin (CLAP main-thread work,
  values it changed, `params_changed`, restart, editor resize).
- Preview hands the engine `processor(Realtime)` once and keeps it there;
  on close `finish_preview` stops, `set_processor(None)` and polls the
  engine up to 2 s for it to come back; `apply` then renders
  `processor(Offline)` with `apply_processor` on a `progress::run` worker
  (tail capped at 30 s) and, if the realtime one never came back, loads a
  fresh instance with the saved state. Repeat / Reopen Last Effect work
  for plugins (`effect_dialog::LastEffect::Plugin`).
- **Presets** (`fastedit-plugins/src/presets.rs`, tested; `Plugin::presets(extra)`,
  `load_preset`, `load_preset_file`, `save_preset(dir, name)`,
  `user_preset_folder`): the plugin's own (VST3: the program list of the
  program-change parameter's unit via IUnitInfo, else that parameter's
  value texts; chosen by setting the parameter; CLAP: preset discovery;
  AU: factory presets) and files: `.vstpreset` (read from / saved to the
  standard VST3 folders, Documents\VST3 Presets\<vendor>\<name> etc.,
  matched by class id; files write the *canonical* id, which on Windows
  is the COM-swapped form of our in-memory hex: `canonical_cid`) and
  FastEdit's `.feplugin` (header lines + raw state) in
  `<config>/Presets/plugin_<format>_<id>` for formats with no file of
  their own. The dialog's Presets list (sorted, Custom first, labels made
  unique by `preset_labels`; Add / Remove for your own files only; hand
  edits and the plugin's own changes flip it to Custom, except for 10
  ticks after a load) follows "Put the Presets list first".
- **Unprocessed changes:** a VST3 keeps its state in the component, which
  only hears parameter changes when it processes. `Plugin` tracks
  `pending` (values set with no processor out) and `save_state` first runs
  a short silent run (`absorb`: 8 × 512 frames; Surge applies a loaded preset only after ~600); `load_state` does too for VST3
  (Native Instruments' controllers only learn loaded values from what the
  component reports while processing). Without it a remembered state or a
  saved preset held the old values (Raum: 29 ms saved, 0 ms back).
- NI's Solid EQ `getParamStringByValue` ignores the value it's given (0.3,
  0.8, 1.0 all read "30 Hz"): the plugin's bug, the normalised values
  round-trip correctly. `examples/preset_roundtrip.rs` checks save → change
  → load on a real plugin.
- Not done: editors on Linux, side-chains.

## Recording (`fastedit-record`, `app/src/recording.rs`)

- **Any mix of sources** at once: input devices, "System audio" and
  individual applications. `SourceId`s are stable strings (`device:<id>`,
  `system`, `app:<program>`: Windows exe name lowercased, macOS bundle id,
  Linux binary/name), saved as `record_source` lines in settings.ini.
- The crate has **no dependency on the rest of FastEdit and nothing that
  builds C**, so `cargo check -p fastedit-record --target
  aarch64-apple-darwin` / `x86_64-unknown-linux-gnu` works from Windows.
  Backends (`win.rs`, `mac.rs`, `linux.rs`) provide `support()`,
  `sources()`, `open(id, name, SinkMaker)`; each stream of a source writes
  interleaved f32 **already at the recording's rate and channels** into its
  own `Sink` (`SinkMaker::sink()`, callable later for streams that appear
  mid-recording; each sink is its own mixer input).
- `mixer.rs` (tested): paced by the wall clock (so a silent/stalled source
  can't hold others up; an idle loopback delivers nothing), each input
  primes to a 120 ms backlog then is read with FastRoute's Catmull-Rom
  drift correction (±0.25% max, on a smoothed backlog); running dry =
  silence until it refills; a backlog past 4× is skipped forward. Peak via
  `fetch_max` on f32 bits.
- **Windows** (`win.rs`, ported from FastRoute `capture.cpp`/`devices.cpp`;
  checked for real with `examples/record_check.rs`: devices, system audio,
  NVDA alone, all three mixed): devices = shared capture with
  `AUTOCONVERTPCM` to our format; system = process loopback **excluding
  FastEdit's own process** (Win10 2004+, `RtlGetVersion` build ≥ 19041), else
  default-output endpoint loopback; apps = process loopback include-tree on
  the program's **root process** (`capture_target`, tested: the Discord /
  Chromium case). App names: session display name, else the exe's
  FileDescription tidied (`tidy_description`), else the file name.
  **windows-rs clears a `PROPVARIANT` on drop** (Drop impl lives in
  `src/extensions/`): the activation blob points at stack params, so the
  PROPVARIANT is `ManuallyDrop` (it was heap corruption, C0000374).
- **App:** keys from GoldWave's manual: F9 records into a new sound,
  Ctrl+F9 into the current sound at the cursor (either stops it again),
  Ctrl+F8 stops, Ctrl+F7 pauses (Sound Forge preset also Ctrl+R into the
  current sound); Shift+F9 /
  Options > Recording Setup (list of sources, Space or the checkbox turns
  one on; chosen sources are listed first, sorted when the list is filled,
  not on each toggle; saved sources not present are listed as "not playing now" /
  "not connected"; Refresh; rate/channels for recordings that start a new
  sound; support problems shown in a Notes field). Control menu: Record New
  Sound, Record into This Sound, Stop Recording, Pause Recording, Speak
  Recording Time (unbound). Stop (F8/Escape) ends a
  recording. The 40 ms tick drains into an `AudioBuilder` (disk cache
  aware) and shows "Recording m:ss" in the status bar. On stop it's
  `paste_at("Record", cursor)` into the current sound (its rate and
  channels, selected channels, recording left selected) or a new sound if
  none was open or the current one's rate differs. Closing FastEdit while
  recording keeps the recording (then the unsaved prompt).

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
- The Keyboard Shortcuts dialog has a Search field (`keymap_dialog::matches`,
  tested: every word in the name, category or shortcut text; a whole
  shortcut like "Ctrl+S" matches only the commands it runs) and "Find by
  Pressing a Key" (the capture prompt, then says who uses it). The tree is
  refilled (`CommandTree::fill`) with the matches, branches opened.
- **Every command is in a menu.** Commands that are keys
  (`Action::Key`) get items at `ids::KEY_CMD_BASE` + their index in
  `keymap::key_commands()` (hold-to-scan left out), placed by
  `state::KEY_MENUS` (Edit > Paste Variants / Adjust Selection / Nudge
  Markers, Control > Play / Varispeed / Move; a test checks each is there
  once); `keymap::menu_id` maps any command to its item so the labels show
  keys.
- View > Set Zoom Step: a check item per `ZOOM_LEVELS` entry
  (`ZOOM_SET_BASE + i`, commands `zoom_set_<step_key>`) and Custom
  (`dialogs::custom_zoom`: milliseconds or samples; `App::custom_zoom`,
  read through `App::zoom_step()`, never `ZOOM_LEVELS[zoom]`; zooming in or
  out from it goes to `time::level_beside`, tested).
- Settings > Behavior varispeed: slowest / fastest (percent) and step in
  semitones or percent (`state::next_speed`, tested; defaults are the old
  1 semitone, 25–400%). Settings > Editing: open / save folders and
  "Start in the folder last opened from or saved to" (on by default;
  `settings::start_dir`, tested; `last_open_folder`/`last_save_folder` in
  settings.ini, kept across the Settings dialog). Save As suggests the
  sound's own name, and its folder when nothing else applies.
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

## Recording: macOS

- `crates/fastedit-record/src/mac.rs` (+ `mac/ffi.rs`, hand-written Core
  Audio / CF / objc / libSystem declarations; `mac/logic.rs`, plain logic
  that `tests/mac_logic.rs` includes so it's tested on every OS). Devices
  (`device:<device UID>`): an IOProc on the device. System (`system`) and
  apps (`app:<bundle id>`): a `CATapDescription` (global stereo tap
  excluding FastEdit's own process object, or a stereo mixdown of the app's
  process objects) → `AudioHardwareCreateProcessTap` → a private aggregate
  device holding only the tap (UID `org.fastedit.record.<pid>.<n>`, never
  listed as an input) → IOProc; torn down in reverse by the monitor thread
  when the `Capture` drops (`Io` / `TapSession` also tear down on drop).
  IOProcs take the first two channels, map them and resample to the
  recording's rate in the callback (`logic::Converter` / `Resampler`:
  64-tap Kaiser sinc, no allocation, rate changes picked up from the
  monitor's 250 ms poll; equal rates pass through bit for bit).
- App grouping (`logic::owner_key`): an ordinary (Dock) app is itself;
  else the outermost `.app` in its executable path (Chrome/Electron
  helpers, Firefox's plugin-container); else the private
  `responsibility_get_pid_responsible_for_pid` (dlsym'd; WebKit's GPU
  process → Safari, `afplay` → Terminal); else its bundle id or executable
  name. Bundle ids that extend the app's (`com.google.Chrome.helper`) also
  belong. Listed: processes running output; `open` takes every process
  object of the app, waits if it's running without audio yet, says "X isn't
  running." otherwise, and re-checks every second (new helpers, restarts:
  `kAudioTapPropertyDescription`, else a new tap).
- Minimum OS: devices on any supported macOS; taps need 14.2
  (`kern.osproductversion` + `dlsym` of the tap calls + `objc_getClass`,
  so nothing 14.2-only is linked and the app still launches on 11).
- Permissions: `NSMicrophoneUsageDescription` and
  `NSAudioCaptureUsageDescription` in the Info.plist (`build-mac.sh`), and
  **keep `com.apple.security.device.audio-input`** in the entitlements
  (hardened runtime refuses input without it). Denied permission gives
  silence, not an error, so: microphone via `AVCaptureDevice
  authorizationStatusForMediaType:`; system audio via the private
  `TCCAccessPreflight` (dlopen'd, as AudioCap does); checked at open and
  every 2 s, failing with a sentence naming the System Settings pane.
- `CLOCK_FROM_OUTPUT` (off): clock the aggregate from the default output
  device like AudioCap; turn on if a tap-only aggregate never calls its
  IOProc on some Mac.
- **Verified:** only `cargo check` / `clippy --all-targets` for
  `aarch64-apple-darwin` and `x86_64-apple-darwin` from Windows, and the
  logic tests on Windows. **Never run on a Mac.** To try it there:
  `cargo test -p fastedit-record`, then
  `cargo run -p fastedit-record --example record` (lists support and
  sources with ids) and
  `... --example record -- 10 out.wav system` / `app:<bundle id>` /
  `device:<uid>` (several ids mix); check the WAV, the permission prompts
  (run from Terminal, Terminal gets them), denying each, an app started
  after recording begins, and that FastEdit's own playback isn't in
  `system` in the app.

## macOS notes

- Don't title a menu "Window" there: wxWidgets takes it as the system
  Window menu and empties it whenever the menu bar is installed, so later
  removals of our items aborted (issue #2). The open-sounds menu is
  "Sounds" on macOS (`state::WINDOW_MENU_TITLE`).

## Recording: Linux

`crates/fastedit-record/src/linux.rs` uses the PulseAudio client API
(`libpulse-binding`; pipewire-pulse serves it on PipeWire). Each `sources()`
/ `support()` call connects, asks and disconnects; each capture owns a
thread running a plain mainloop + context in 50 ms turns (so all the
binding's non-`Send` objects stay on one thread and drop never waits
longer). No autospawn. Devices `device:<source name>` (monitors left out,
DONT_MOVE so an unplugged mic fails rather than recording another one);
`system` = `@DEFAULT_MONITOR@` (includes FastEdit's own playback; follows
a new default output); `app:<application.process.binary, else
application.name>`: one monitor stream per sink input (`set_monitor_stream`
on its sink's monitor index, like pavucontrol), sink-input events followed
(new streams join, moved ones are re-made, FastEdit's own pid left out);
an app with nothing playing records silence until it plays. Sinks of
ended streams are reused so mixer inputs don't pile up. Pure logic in
`linux_logic.rs` (tested on every OS). Check from Windows with
`LIBPULSE_NO_PKG_CONFIG=1` (cross pkg-config fails otherwise).
**Verified:** only `check`/`clippy --target x86_64-unknown-linux-gnu` and
the logic tests; never run against a server.

## Roadmap / not done

Checking the Linux app with Orca and the macOS app with VoiceOver; Linux
Text to Speech voices; GPU waveform view for sighted collaborators;
system clipboard; FastPlay convolution
and 3D audio (HRTF) ports; noise reduction; recording on macOS/Linux checked on real machines; a stable (tagged) release for the updater's Stable channel.
