//! Audio Units (macOS): effect components (`aufx`) and music effects
//! (`aumf`), version 2, and version 3 extensions through the system's
//! version 2 bridge.
//!
//! Audio Units aren't files in plugin folders but components the system
//! keeps a list of, so scanning works on a pseudo folder, [`FOLDER`]
//! ("Audio Units"), which [`default_folders`](crate::default_folders) lists
//! on macOS. [`find_modules`](crate::find_modules) expands it into one
//! pseudo module per component, `Audio Units/aufx:dely:appl/Apple: AUDelay`
//! (the folder, the component's id, its name), listed in process: listing
//! reads only the system's registry, no plugin code. Each one is then
//! scanned like any module, in a child process, which opens it to make sure
//! it works. Its cache stamp is the component's version, so an update is
//! scanned again.
//!
//! Everything in this file is plain logic that compiles and is tested on
//! every system; the hosting itself (`host`, `cocoa`, `ffi`) is macOS only.

// Most of this is only called by the macOS host (and the tests).
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};

use crate::TailLength;

#[cfg(target_os = "macos")]
mod cocoa;
#[cfg(target_os = "macos")]
mod ffi;
#[cfg(target_os = "macos")]
mod host;

#[cfg(target_os = "macos")]
pub(crate) use host::{AuPlugin, AuProcessor, aupreset_is_for, list, scan, stamp};

/// Pseudo modules for every Audio Unit effect: none off macOS.
#[cfg(not(target_os = "macos"))]
pub(crate) fn list() -> Vec<PathBuf> {
    Vec::new()
}

/// The pseudo folder that stands for every Audio Unit effect on the
/// system.
pub const FOLDER: &str = "Audio Units";

/// `kAudioUnitType_Effect`.
pub(crate) const TYPE_EFFECT: u32 = u32::from_be_bytes(*b"aufx");
/// `kAudioUnitType_MusicEffect`.
pub(crate) const TYPE_MUSIC_EFFECT: u32 = u32::from_be_bytes(*b"aumf");

/// A component's type, subtype and manufacturer: what identifies an Audio
/// Unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AuId {
    pub kind: u32,
    pub sub: u32,
    pub manu: u32,
}

/// A four-character code as an id part: the four characters when they're
/// all letters, digits, `_` or `-` ("dely"), otherwise `0x` and eight hex
/// digits, so the id never holds spaces, colons or anything a file or an
/// ini line would trip on.
pub(crate) fn code_text(code: u32) -> String {
    let b = code.to_be_bytes();
    if b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')) {
        b.iter().map(|&c| c as char).collect()
    } else {
        format!("0x{code:08X}")
    }
}

/// The reverse of [`code_text`].
pub(crate) fn parse_code(s: &str) -> Option<u32> {
    if let Some(hex) = s.strip_prefix("0x") {
        return (hex.len() == 8).then(|| u32::from_str_radix(hex, 16).ok()).flatten();
    }
    let b: [u8; 4] = s.as_bytes().try_into().ok()?;
    b.iter().all(|c| c.is_ascii_graphic()).then(|| u32::from_be_bytes(b))
}

impl AuId {
    /// "aufx:dely:appl".
    pub fn text(&self) -> String {
        format!("{}:{}:{}", code_text(self.kind), code_text(self.sub), code_text(self.manu))
    }

    pub fn parse(s: &str) -> Option<AuId> {
        let mut it = s.trim().split(':');
        let id = AuId { kind: parse_code(it.next()?)?, sub: parse_code(it.next()?)?, manu: parse_code(it.next()?)? };
        it.next().is_none().then_some(id)
    }
}

/// Whether components of this type are effects FastEdit can use.
pub(crate) fn is_effect_type(kind: u32) -> bool {
    kind == TYPE_EFFECT || kind == TYPE_MUSIC_EFFECT
}

/// What the type is called, for [`PluginDesc::features`](crate::PluginDesc).
pub(crate) fn type_feature(kind: u32) -> &'static str {
    if kind == TYPE_MUSIC_EFFECT { "Music Effect" } else { "Effect" }
}

/// A component's name is "Manufacturer: Name" by convention: split it into
/// (vendor, name). Without the prefix the manufacturer code stands in for
/// the vendor.
pub(crate) fn split_name(full: &str, manu: u32) -> (String, String) {
    match full.split_once(':') {
        Some((v, n)) if !v.trim().is_empty() && !n.trim().is_empty() => (v.trim().to_string(), n.trim().to_string()),
        _ => {
            let vendor = String::from_utf8_lossy(&manu.to_be_bytes()).trim().to_string();
            (vendor, full.trim().to_string())
        }
    }
}

/// A component version (`0xMMMMmmbb`) as "major.minor.bugfix".
pub(crate) fn version_text(v: u32) -> String {
    format!("{}.{}.{}", v >> 16, (v >> 8) & 0xFF, v & 0xFF)
}

/// The pseudo module for one component: `Audio Units/<id>/<name>`. The
/// name is only there so progress and error reports read well.
pub(crate) fn module_path(id: &AuId, full_name: &str) -> PathBuf {
    let name: String = full_name.chars().map(|c| if matches!(c, '/' | '\\') || c.is_control() { '-' } else { c }).collect();
    PathBuf::from(format!("{FOLDER}/{}/{}", id.text(), name.trim()))
}

/// The component a pseudo module stands for (the name part is optional).
pub(crate) fn module_id(path: &Path) -> Option<AuId> {
    let s = path.to_str()?;
    let mut parts = s.split(['/', '\\']);
    (parts.next()? == FOLDER).then_some(())?;
    AuId::parse(parts.next()?)
}

/// Whether `path` is the pseudo folder itself.
pub(crate) fn is_folder(path: &Path) -> bool {
    path.as_os_str() == FOLDER
}

/// Whether `path` is one component's pseudo module.
pub(crate) fn is_module(path: &Path) -> bool {
    module_id(path).is_some()
}

/// Where `.aupreset` files for a plugin live: `Library/Audio/Presets/
/// <manufacturer>/<plugin>` in the user's home (first: where new ones are
/// saved), then the system's.
pub(crate) fn preset_folders(vendor: &str, name: &str) -> Vec<PathBuf> {
    let sub = |root: PathBuf| root.join(crate::file_name_safe(vendor)).join(crate::file_name_safe(name));
    let mut roots: Vec<PathBuf> = dirs::home_dir().map(|h| h.join("Library/Audio/Presets")).into_iter().collect();
    roots.push("/Library/Audio/Presets".into());
    roots.into_iter().map(sub).collect()
}

/// Whether an `.aupreset`'s `type`, `subtype` and `manufacturer` numbers
/// (signed 32-bit in the file, so read as any integer) name this component.
pub(crate) fn preset_keys_match(id: &AuId, kind: i64, sub: i64, manu: i64) -> bool {
    kind as u32 == id.kind && sub as u32 == id.sub && manu as u32 == id.manu
}

/// Seconds (latency) as whole frames.
pub(crate) fn secs_to_frames(secs: f64, rate: f64) -> usize {
    if secs.is_finite() && secs > 0.0 { (secs * rate).round().min(1e9) as usize } else { 0 }
}

/// An Audio Unit's tail time: anything over an hour (or not a number) is
/// taken as endless.
pub(crate) fn tail_length(secs: f64, rate: f64) -> TailLength {
    if !secs.is_finite() || secs > 3600.0 { TailLength::Infinite } else { TailLength::Frames(secs_to_frames(secs, rate)) }
}

// --- parameters -------------------------------------------------------------

pub(crate) const UNIT_INDEXED: u32 = 1;
pub(crate) const UNIT_BOOLEAN: u32 = 2;
pub(crate) const UNIT_CUSTOM: u32 = 26;

pub(crate) const FLAG_CF_NAME_RELEASE: u32 = 1 << 4;
pub(crate) const FLAG_METER_READ_ONLY: u32 = 1 << 15;
pub(crate) const FLAG_HAS_CLUMP: u32 = 1 << 20;
pub(crate) const FLAG_VALUES_HAVE_STRINGS: u32 = 1 << 21;
pub(crate) const FLAG_HAS_CF_NAME: u32 = 1 << 27;
pub(crate) const FLAG_IS_READABLE: u32 = 1 << 30;
pub(crate) const FLAG_IS_WRITABLE: u32 = 1 << 31;

/// The text for an `AudioUnitParameterUnit` (empty for none or unknown).
pub(crate) fn unit_name(unit: u32) -> &'static str {
    match unit {
        3 => "%",
        4 => "s",
        5 => "samples",
        6 | 15 => "degrees",
        7 => "x",
        8 => "Hz",
        9 | 20 => "cents",
        10 => "semitones",
        13 => "dB",
        21 => "octaves",
        22 => "BPM",
        23 => "beats",
        24 => "ms",
        25 => "ratio",
        _ => "",
    }
}

/// How a parameter is shown: (steps, is a list of choices, read-only).
/// Indexed parameters step through `min..=max`; booleans are a switch.
/// Read-only: readable but not writable, or a meter.
pub(crate) fn classify(unit: u32, flags: u32, min: f64, max: f64) -> (u32, bool, bool) {
    let span = max - min;
    let steps = match unit {
        UNIT_INDEXED if span.is_finite() && span > 0.0 => span.round().min(1e6) as u32,
        UNIT_BOOLEAN if span > 0.0 => 1,
        _ => 0,
    };
    let read_only = (flags & FLAG_IS_READABLE != 0 && flags & FLAG_IS_WRITABLE == 0) || flags & FLAG_METER_READ_ONLY != 0;
    (steps, unit == UNIT_INDEXED && steps > 0, read_only)
}

/// A value's text when the plugin gives none: from its value strings
/// (indexed parameters: string `value - min`), "On"/"Off" for a switch, or
/// the number and unit.
pub(crate) fn fallback_text(value: f64, min: f64, unit: u32, unit_text: &str, strings: &[String]) -> String {
    if !strings.is_empty() {
        let i = (value - min).round();
        if i >= 0.0
            && let Some(s) = strings.get(i as usize)
        {
            return s.clone();
        }
    }
    if unit == UNIT_BOOLEAN {
        return if value >= 0.5 { "On".into() } else { "Off".into() };
    }
    let n = crate::format_number(value);
    if unit_text.is_empty() { n } else { format!("{n} {unit_text}") }
}

/// Text typed for a parameter, the simple ways: one of its value strings
/// (any case), on/off for a switch, or a number with or without the unit.
pub(crate) fn parse_text(text: &str, min: f64, unit: u32, unit_text: &str, strings: &[String]) -> Option<f64> {
    let t = text.trim();
    if let Some(i) = strings.iter().position(|s| s.trim().eq_ignore_ascii_case(t)) {
        return Some(min + i as f64);
    }
    if unit == UNIT_BOOLEAN {
        match t.to_ascii_lowercase().as_str() {
            "on" | "yes" | "true" => return Some(1.0),
            "off" | "no" | "false" => return Some(0.0),
            _ => {}
        }
    }
    let t = if unit_text.is_empty() { t } else { t.strip_suffix(unit_text).unwrap_or(t).trim() };
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delay() -> AuId {
        AuId { kind: TYPE_EFFECT, sub: u32::from_be_bytes(*b"dely"), manu: u32::from_be_bytes(*b"appl") }
    }

    #[test]
    fn codes_and_ids_round_trip() {
        assert_eq!(code_text(TYPE_EFFECT), "aufx");
        assert_eq!(parse_code("aufx"), Some(TYPE_EFFECT));
        // Spaces, colons and high bytes go as hex.
        let odd = u32::from_be_bytes(*b"Ab: ");
        assert_eq!(code_text(odd), "0x41623A20");
        assert_eq!(parse_code("0x41623A20"), Some(odd));
        assert_eq!(code_text(0xA9FF_0001), "0xA9FF0001");
        assert_eq!(parse_code("0x123"), None);
        assert_eq!(parse_code("abc"), None);
        assert_eq!(parse_code("abcde"), None);
        let id = delay();
        assert_eq!(id.text(), "aufx:dely:appl");
        assert_eq!(AuId::parse("aufx:dely:appl"), Some(id));
        let id2 = AuId { sub: odd, ..id };
        assert_eq!(AuId::parse(&id2.text()), Some(id2));
        assert_eq!(AuId::parse("aufx:dely"), None);
        assert_eq!(AuId::parse("aufx:dely:appl:more"), None);
        assert!(is_effect_type(TYPE_MUSIC_EFFECT));
        assert!(!is_effect_type(u32::from_be_bytes(*b"aumu")));
    }

    #[test]
    fn pseudo_modules() {
        let id = delay();
        let p = module_path(&id, "Apple: AUDelay");
        assert_eq!(p.file_name().unwrap(), "Apple: AUDelay");
        assert_eq!(module_id(&p), Some(id));
        assert!(is_module(&p));
        assert!(!is_module(Path::new(FOLDER)));
        assert!(is_folder(Path::new(FOLDER)));
        // The name may be left off, and can't add path parts.
        assert_eq!(module_id(Path::new("Audio Units/aufx:dely:appl")), Some(id));
        let q = module_path(&id, "Maker: In/Out");
        assert_eq!(q.file_name().unwrap(), "Maker: In-Out");
        assert_eq!(module_id(&q), Some(id));
        assert_eq!(module_id(Path::new("/Library/Audio Units/aufx:dely:appl")), None);
        assert_eq!(module_id(Path::new("Reverb.clap")), None);
    }

    #[test]
    fn names_versions_and_units() {
        let id = delay();
        assert_eq!(split_name("Apple: AUDelay", id.manu), ("Apple".into(), "AUDelay".into()));
        assert_eq!(split_name("Lone", id.manu), ("appl".into(), "Lone".into()));
        assert_eq!(split_name("Odd: ", id.manu), ("appl".into(), "Odd:".into()));
        assert_eq!(version_text(0x0001_0203), "1.2.3");
        assert_eq!(unit_name(13), "dB");
        assert_eq!(unit_name(999), "");
        assert_eq!(secs_to_frames(0.01, 44_100.0), 441);
        assert_eq!(secs_to_frames(-1.0, 44_100.0), 0);
        assert_eq!(tail_length(2.0, 48_000.0), TailLength::Frames(96_000));
        assert_eq!(tail_length(f64::INFINITY, 48_000.0), TailLength::Infinite);
        assert_eq!(tail_length(1e9, 48_000.0), TailLength::Infinite);
    }

    #[test]
    fn preset_files_matched_by_their_numbers() {
        let id = delay();
        let (k, s, m) = (id.kind as i32 as i64, id.sub as i64, id.manu as i64);
        assert!(preset_keys_match(&id, k, s, m));
        assert!(!preset_keys_match(&id, k, s, m + 1));
        // A code with the top bit set is negative in the file.
        let hi = AuId { manu: 0x8000_0001, ..id };
        assert!(preset_keys_match(&hi, k, s, 0x8000_0001u32 as i32 as i64));
        let f = preset_folders("Apple", "AU/Delay");
        assert_eq!(f.len(), 2);
        assert!(f[0].ends_with("Library/Audio/Presets/Apple/AU_Delay"));
        assert_eq!(f[1], Path::new("/Library/Audio/Presets/Apple/AU_Delay"));
    }

    #[test]
    fn parameter_kinds_and_text() {
        let rw = FLAG_IS_READABLE | FLAG_IS_WRITABLE;
        assert_eq!(classify(UNIT_INDEXED, rw, 0.0, 3.0), (3, true, false));
        assert_eq!(classify(UNIT_BOOLEAN, rw, 0.0, 1.0), (1, false, false));
        assert_eq!(classify(13, rw, -96.0, 24.0), (0, false, false));
        assert!(classify(13, FLAG_IS_READABLE, 0.0, 1.0).2);
        assert!(classify(13, rw | FLAG_METER_READ_ONLY, 0.0, 1.0).2);
        // Old plugins set neither flag: still writable.
        assert!(!classify(13, 0, 0.0, 1.0).2);
        let modes = vec!["Low".to_string(), "High".to_string()];
        assert_eq!(fallback_text(2.0, 1.0, UNIT_INDEXED, "", &modes), "High");
        assert_eq!(fallback_text(7.0, 1.0, UNIT_INDEXED, "", &modes), "7");
        assert_eq!(fallback_text(1.0, 0.0, UNIT_BOOLEAN, "", &[]), "On");
        assert_eq!(fallback_text(-6.5, -96.0, 13, "dB", &[]), "-6.5 dB");
        assert_eq!(parse_text("high", 1.0, UNIT_INDEXED, "", &modes), Some(2.0));
        assert_eq!(parse_text("off", 0.0, UNIT_BOOLEAN, "", &[]), Some(0.0));
        assert_eq!(parse_text("-3 dB", -96.0, 13, "dB", &[]), Some(-3.0));
        assert_eq!(parse_text("12.5", 0.0, 24, "ms", &[]), Some(12.5));
        assert_eq!(parse_text("loud", 0.0, 13, "dB", &[]), None);
    }
}
