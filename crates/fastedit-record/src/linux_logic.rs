//! The Linux backend's plain logic: no PulseAudio calls, so it's built and
//! tested on every OS (`linux.rs` does the talking to the server).
//!
//! What the server tells us is copied into the small structs here
//! ([`InputDevice`], [`PlayStream`]); these functions decide what's listed,
//! what it's called, and which playback streams belong to an app source.

// On other systems only the tests use this module.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::BTreeMap;

use crate::{Error, SourceId, SourceInfo, SourceKind, failed, fallback_name};

/// What recording one source captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// A PulseAudio source, by name (`alsa_input.pci-0000_00_1f.3.analog-stereo`).
    Device(String),
    /// The default output's monitor.
    System,
    /// Every playback stream of this program.
    App(String),
}

/// The source id as something to record. Names go to the server as C
/// strings, so one holding a NUL is refused here (the binding would panic).
pub(crate) fn target(id: &SourceId) -> Result<Target, Error> {
    let key = id.key();
    let bad = || failed("That isn't something FastEdit can record from.");
    match id.kind() {
        Some(SourceKind::System) => Ok(Target::System),
        _ if key.is_empty() || key.contains('\0') => Err(bad()),
        Some(SourceKind::Device) => Ok(Target::Device(key.to_string())),
        Some(SourceKind::App) => Ok(Target::App(key.to_string())),
        None => Err(bad()),
    }
}

/// An input (PulseAudio source) as the server lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InputDevice {
    pub name: String,
    pub description: Option<String>,
    /// A sink's monitor (what an output plays), not a real input.
    pub is_monitor: bool,
}

/// The real inputs (monitors left out: system audio covers the default
/// one), named by their description, the server's default marked.
pub(crate) fn devices(list: &[InputDevice], default: Option<&str>) -> Vec<SourceInfo> {
    list.iter()
        .filter(|d| !d.is_monitor && !d.name.is_empty())
        .map(|d| SourceInfo {
            id: SourceId::device(&d.name),
            name: nonempty(d.description.as_deref()).unwrap_or(&d.name).to_string(),
            kind: SourceKind::Device,
            default: default == Some(d.name.as_str()),
        })
        .collect()
}

/// A playback stream (sink input) as the server lists it: the properties
/// we use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PlayStream {
    /// The sink input's index.
    pub index: u32,
    /// The sink (output) it plays to.
    pub sink: u32,
    /// `application.process.binary` ("firefox").
    pub binary: Option<String>,
    /// `application.name` ("Firefox").
    pub app_name: Option<String>,
    /// `application.process.id`, as the server has it (a string).
    pub pid: Option<String>,
}

fn nonempty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// The program a stream belongs to, as kept in `app:<program>`: its binary,
/// else its application name. None for streams that no application owns
/// (a loopback, a filter's output), which aren't offered as apps.
pub(crate) fn program(s: &PlayStream) -> Option<&str> {
    nonempty(s.binary.as_deref()).or_else(|| nonempty(s.app_name.as_deref()))
}

/// FastEdit's own playback (by process id).
pub(crate) fn is_ours(s: &PlayStream, own_pid: u32) -> bool {
    s.pid.as_deref().and_then(|p| p.trim().parse::<u32>().ok()) == Some(own_pid)
}

/// Whether an app source for `prog` records this stream.
pub(crate) fn belongs(s: &PlayStream, prog: &str, own_pid: u32) -> bool {
    !is_ours(s, own_pid) && program(s) == Some(prog)
}

/// The applications with playback streams open, one entry per program
/// (FastEdit left out). Named by their application name (from the oldest
/// stream that has one), else from the program; two programs giving the
/// same name (Electron apps saying "Chromium") get the program added.
pub(crate) fn apps(list: &[PlayStream], own_pid: u32) -> Vec<SourceInfo> {
    let mut sorted: Vec<&PlayStream> = list.iter().collect();
    sorted.sort_by_key(|s| s.index);
    // program -> name
    let mut found: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for s in sorted {
        if is_ours(s, own_pid) {
            continue;
        }
        let Some(p) = program(s) else { continue };
        let name = found.entry(p).or_insert(None);
        if name.is_none() {
            *name = nonempty(s.app_name.as_deref());
        }
    }
    let named: Vec<(&str, String)> = found
        .into_iter()
        .map(|(p, n)| (p, n.map_or_else(|| fallback_name(&SourceId::app(p)), str::to_string)))
        .collect();
    named
        .iter()
        .map(|(p, n)| {
            let clash = named.iter().filter(|(_, m)| m.to_lowercase() == n.to_lowercase()).count() > 1;
            SourceInfo {
                id: SourceId::app(p),
                name: if clash { format!("{n} ({p})") } else { n.clone() },
                kind: SourceKind::App,
                default: false,
            }
        })
        .collect()
}

/// Bytes in one frame of `channels` channels of `f32`.
pub(crate) fn frame_bytes(channels: usize) -> usize {
    4 * channels.max(1)
}

/// How much the server should send at a time: 20 ms. (Left at the server's
/// default it can be two seconds, which would run the mixer's 120 ms
/// backlog dry between deliveries.)
pub(crate) fn fragment_bytes(rate: u32, channels: usize) -> u32 {
    let frames = (rate / 50).max(1);
    frames * frame_bytes(channels) as u32
}

/// Little-endian `f32` bytes into `out`; returns how many samples were
/// written (whole samples only, at most `out.len()`). The bytes needn't be
/// aligned.
pub(crate) fn le_f32(bytes: &[u8], out: &mut [f32]) -> usize {
    let mut n = 0;
    let (samples, _) = bytes.as_chunks::<4>();
    for (d, b) in out.iter_mut().zip(samples) {
        *d = f32::from_le_bytes(*b);
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(index: u32, binary: Option<&str>, name: Option<&str>, pid: Option<&str>) -> PlayStream {
        PlayStream {
            index,
            sink: 0,
            binary: binary.map(str::to_string),
            app_name: name.map(str::to_string),
            pid: pid.map(str::to_string),
        }
    }

    #[test]
    fn targets_from_ids() {
        assert_eq!(target(&SourceId::system()).unwrap(), Target::System);
        assert_eq!(
            target(&SourceId::device("alsa_input.usb-mic")).unwrap(),
            Target::Device("alsa_input.usb-mic".into())
        );
        assert_eq!(target(&SourceId::app("firefox")).unwrap(), Target::App("firefox".into()));
        assert!(target(&SourceId::app("")).is_err());
        assert!(target(&SourceId::device("a\0b")).is_err());
        assert!(target(&SourceId("nonsense".into())).is_err());
    }

    #[test]
    fn devices_leave_out_monitors_and_mark_the_default() {
        let list = [
            InputDevice { name: "alsa_input.mic".into(), description: Some("Built-in Microphone".into()), is_monitor: false },
            InputDevice {
                name: "alsa_output.speakers.monitor".into(),
                description: Some("Monitor of Speakers".into()),
                is_monitor: true,
            },
            InputDevice { name: "alsa_input.usb".into(), description: Some("  ".into()), is_monitor: false },
        ];
        let d = devices(&list, Some("alsa_input.usb"));
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].id, SourceId::device("alsa_input.mic"));
        assert_eq!(d[0].name, "Built-in Microphone");
        assert!(!d[0].default);
        // No description: the name.
        assert_eq!(d[1].name, "alsa_input.usb");
        assert!(d[1].default);
        assert!(d.iter().all(|s| s.kind == SourceKind::Device));
    }

    #[test]
    fn program_prefers_the_binary_then_the_name() {
        assert_eq!(program(&stream(1, Some("firefox"), Some("Firefox"), None)), Some("firefox"));
        assert_eq!(program(&stream(1, Some(" "), Some("Firefox"), None)), Some("Firefox"));
        assert_eq!(program(&stream(1, None, Some("mpv"), None)), Some("mpv"));
        assert_eq!(program(&stream(1, None, None, None)), None);
    }

    #[test]
    fn our_own_streams_are_recognised_by_pid() {
        let s = stream(1, Some("fastedit"), Some("FastEdit"), Some("4242"));
        assert!(is_ours(&s, 4242));
        assert!(!is_ours(&s, 1));
        assert!(!belongs(&s, "fastedit", 4242));
        assert!(belongs(&s, "fastedit", 1));
        assert!(!is_ours(&stream(1, None, None, Some("x")), 4242));
        assert!(!belongs(&stream(2, Some("firefox"), None, Some("7")), "chrome", 4242));
    }

    #[test]
    fn apps_are_grouped_by_program_and_named() {
        let list = [
            stream(9, Some("firefox"), Some("Firefox"), Some("100")),
            stream(3, Some("firefox"), None, Some("100")),
            stream(4, Some("fastedit"), Some("FastEdit"), Some("55")),
            stream(5, Some("spotify"), None, Some("200")),
            // A loopback: no application.
            stream(6, None, None, None),
            // Two Electron apps and a browser all calling themselves Chromium.
            stream(7, Some("discord"), Some("Chromium"), Some("300")),
            stream(8, Some("chromium-browser"), Some("Chromium"), Some("301")),
        ];
        let a = apps(&list, 55);
        let got: Vec<(&str, &str)> = a.iter().map(|s| (s.id.0.as_str(), s.name.as_str())).collect();
        assert_eq!(
            got,
            [
                ("app:chromium-browser", "Chromium (chromium-browser)"),
                ("app:discord", "Chromium (discord)"),
                ("app:firefox", "Firefox"),
                ("app:spotify", "Spotify"),
            ]
        );
        assert!(a.iter().all(|s| s.kind == SourceKind::App && !s.default));
    }

    #[test]
    fn samples_from_unaligned_bytes() {
        let mut bytes = vec![0u8];
        for v in [0.5f32, -1.0, 0.25] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.push(7); // a stray byte: not a whole sample
        let mut out = [0f32; 8];
        assert_eq!(le_f32(&bytes[1..], &mut out), 3);
        assert_eq!(&out[..3], &[0.5, -1.0, 0.25]);
        let mut small = [0f32; 2];
        assert_eq!(le_f32(&bytes[1..], &mut small), 2);
    }

    #[test]
    fn fragments_are_whole_frames_of_20_ms() {
        assert_eq!(fragment_bytes(48_000, 2), 960 * 8);
        assert_eq!(fragment_bytes(44_100, 1), 882 * 4);
        assert_eq!(fragment_bytes(10, 2), 8);
        assert_eq!(frame_bytes(0), 4);
    }
}
