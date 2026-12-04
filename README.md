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
Prism and the C runtime are linked statically, so `fastedit.exe` needs only
DLLs that ship with Windows: the exe on its own is the whole app.

## Building (macOS)

Requires Rust, CMake and the Xcode command line tools.

```
./build-mac.sh              # release -> target/release/FastEdit.app
./build-mac.sh --debug      # debug   -> target/debug/FastEdit.app
./build-mac.sh --universal  # arm64 + x86_64 -> target/universal/FastEdit.app
./build-mac.sh --dist       # also dist/FastEdit-macos-<arch>.zip and .dmg
open target/release/FastEdit.app
```

The bundle links only system frameworks. Local builds are ad-hoc signed. Set
`MACOS_SIGN_IDENTITY` to a "Developer ID Application" identity to sign with
the hardened runtime; with `--dist` and either `MACOS_NOTARY_PROFILE` or
`ASC_KEY_ID` + `ASC_ISSUER_ID` (App Store Connect API key) it also notarizes
and staples. CI does this for the "latest" release using the repo secrets
`MACOS_CERT_P12_B64`, `MACOS_CERT_PASSWORD`, `MACOS_SIGN_IDENTITY`,
`ASC_KEY_P8_B64`, `ASC_KEY_ID` and `ASC_ISSUER_ID`. `cargo test --workspace`
works as usual.

## Building (Linux)

Plain cargo: `cargo build --release` gives `target/release/fastedit`, and
`cargo test --workspace` works too. wxWidgets and Prism are built from source
the first time, so that build takes a few minutes. You need Rust, CMake and a
C++ compiler, plus these development packages. On Fedora:

```sh
sudo dnf install gcc-c++ cmake clang-libs gtk3-devel pipewire-devel \
  alsa-lib-devel dbus-devel speech-dispatcher-devel libXtst-devel \
  libxkbcommon-devel libSM-devel libICE-devel libjpeg-turbo-devel \
  expat-devel libtiff-devel mesa-libGL-devel mesa-libEGL-devel wayland-devel \
  pulseaudio-libs-devel
```

On Debian/Ubuntu: `build-essential cmake libclang-dev libgtk-3-dev
libpipewire-0.3-dev libasound2-dev libdbus-1-dev libspeechd-dev libxtst-dev
libxkbcommon-dev libsm-dev libice-dev libjpeg-dev libexpat1-dev libtiff-dev
libgl-dev libegl-dev libwayland-dev libpulse-dev`.

(`pulseaudio-libs-devel` / `libpulse-dev` is only the PulseAudio client
library, used for recording; on PipeWire systems pipewire-pulse answers it.
It doesn't install the PulseAudio server.)

Speech goes to Orca automatically (Speech Dispatcher can be picked in
Settings). Prism has no render-to-audio voices on Linux, so Tools > Text to
Speech has nothing to offer there yet. Builds and passes the tests on
Fedora; not yet tried with Orca.

## Packaging and releases

`cargo xtask package` (on Windows: `build.cmd xtask package`) builds the
release app and writes this platform's release asset into `dist/`, named as
the [ship-shape](https://github.com/accessware/ship-shape) updater expects:

| Platform | Asset | Contents |
| --- | --- | --- |
| Windows | `FastEdit.zip` | `fastedit.exe` |
| macOS | `FastEdit.dmg` | `FastEdit.app` (from `./build-mac.sh --dist`, which also leaves `FastEdit-macos-<arch>.zip`) |
| Linux | `FastEdit.tar.gz` | `fastedit` |

When `MINISIGN_KEY` is set (the secret key file's contents, as `minisign -G`
writes it) and `MINISIGN_PASSWORD` (its password), each asset gets a
`.minisig` signature beside it, which ship-shape checks before installing an
update. Without them the assets are left unsigned.

`cargo xtask keygen <dir>` makes a new key pair with a random password:
`fastedit.key` (store as the `MINISIGN_KEY` repo secret), `fastedit.password`
(`MINISIGN_PASSWORD`) and `fastedit.pub`, whose second line is the public key
the app gives ship-shape. Keep the first two out of the repository.
`cargo xtask verify <file> <fastedit.pub>` checks a signed asset.

CI builds all three on every push to main and replaces the `latest`
pre-release. Its notes list the commits, newest first, as `- 1a2b3c4
subject`, which ship-shape's Dev channel compares against the commit the
running build reports (`FASTEDIT_SHORT_HASH`, set by `app/build.rs`).

In the app, Help > Check for Updates looks for a newer build, and FastEdit
also checks quietly at startup (Settings > Updates turns that off and picks
the channel: Development builds, or Stable releases once there are tagged
ones). An accepted update is downloaded, its signature checked, and FastEdit
restarts into the new version; sounds with unsaved changes are asked about
first.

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

## License

FastEdit is released under the [MIT License](LICENSE).

It builds on third-party code under its own licences:

- **LAME** (MP3 encoding, via `mp3lame-encoder`): LGPL. It's linked into the
  release builds; the complete FastEdit source is here, so you can rebuild
  with your own LAME.
- **Signalsmith Stretch** (vendored in `crates/fastedit-dsp/vendor/`): MIT.
- **Sonic** (ported to Rust in `crates/fastedit-dsp/src/timepitch.rs`):
  Apache-2.0.
- **wxWidgets** (via wxDragon): wxWindows Library Licence. **Prism** (via
  prismer), **cpal**, **Symphonia**, **flacenc**, **vorbis_rs** (libvorbis,
  libogg: BSD) and the other Rust crates: see each crate's licence.
