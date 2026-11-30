# FastEdit

A fast, blind-first, single-track audio editor in the spirit of GoldWave.
Keyboard-driven, every action spoken through your screen reader, native
accessible dialogs on Windows, macOS and Linux.

## Building (Windows)

Requires Rust, CMake, and **Visual Studio 2022** Build Tools with the C++
workload and **ATL** (Prism's JAWS/SAPI/ZoomText backends need it).

```
build.cmd build            # debug
build.cmd build --release
build.cmd test --workspace
build.cmd run -- path\to\file.wav
```

`build.cmd` runs cargo inside the VS 2022 `vcvars64` environment, and
`.cargo/config.toml` pins CMake to the "Visual Studio 17 2022" generator.
Prism is linked statically, so `fastedit.exe` needs only the VC++ runtime.

## Building (macOS)

Requires Rust, CMake and the Xcode command line tools.

```
./build-mac.sh              # release -> target/release/FastEdit.app
./build-mac.sh --debug      # debug   -> target/debug/FastEdit.app
./build-mac.sh --universal  # arm64 + x86_64 -> target/universal/FastEdit.app
open target/release/FastEdit.app
```

The bundle is ad-hoc signed and links only system frameworks, so it can be
copied to /Applications. It is not notarized: on another Mac, right-click >
Open the first time. `cargo test --workspace` works as usual.

## Building (Linux)

`cargo build`. Linux needs GTK 3, PipeWire, D-Bus and Speech
Dispatcher dev packages (`libgtk-3-dev libpipewire-0.3-dev libdbus-1-dev
libspeechd-dev libclang-dev`). **Not yet built or tested on Linux.**

## Architecture

| Crate | Role |
| --- | --- |
| `fastedit-core` | Piece-table sample storage (cut/paste/undo are O(pieces), not O(samples)), document, markers, undo, file I/O (Symphonia decode; WAV 16/24/32f encode) |
| `fastedit-dsp` | Effects as realtime-safe in-place processors; the same code runs live preview and offline rendering |
| `fastedit-engine` | Playback via cpal: WASAPI shared (Windows), CoreAudio (macOS), native PipeWire (Linux). Lock-free command queue; no allocation or locks in the callback |
| `fastedit-speech` | Speech + braille via [Prism](https://github.com/ethindp/prism) ([prismer](https://github.com/accessware/prismer)); re-picks the backend when a screen reader starts or exits |
| `app` | wxWidgets UI via wxDragon: native Win32 / Cocoa / GTK controls |

## Keys

F2 play selection · F3 play from cursor · F4 play all · Space play/stop ·
F5/F6 hold to scan back/forward · F7 pause · F8 stop (cursor moves there) ·
`[` / `]` start/finish marker (works while playing) · Up/Down zoom (seek
step 1 sample … 10 minutes) · Left/Right seek by zoom step · Home/End ·
Ctrl+Left/Right jump to markers · 1–6 speak position, markers, length,
info, peak · F1 full list.

In effect dialogs: **F4 previews** (loops the selection, follows parameter
changes live), **F8 stops**.

## Effects (27)

Volume: Change Volume, Fade In/Out (linear, equal power, log), Maximize,
Silence · Filter: Low/High Pass (12/24/48 dB/oct), Band Pass, Notch,
3-band Equalizer, DC Offset · Dynamics: Compressor, Limiter, Noise Gate ·
Echo, Reverb (Freeverb) · Flanger, Chorus, Tremolo · Distortion ·
Pan, Stereo Width, Channel Mixer, Swap, Mix to Mono · Invert, Reverse.

## Not done yet

- Waveform display for sighted collaborators (GPU drawing planned here)
- Effects run on the UI thread with a busy cursor; move to a worker with a progress dialog
- Pitch/time stretch, resample, noise reduction, spectral tools, more GoldWave/FastPlay-style effects
- Effect presets; configurable play-button modes and scan speed; options dialog
- System clipboard, multiple documents, recording, FLAC/MP3/Opus export
- Checking that the per-OS backends actually work on macOS and Linux
