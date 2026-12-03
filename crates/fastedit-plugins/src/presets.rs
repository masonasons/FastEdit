//! Presets: a plugin's own (VST3 programs, CLAP presets, AU factory
//! presets) and preset files: `.vstpreset` (VST3's own format, read from
//! and saved to the standard VST3 preset folders so other hosts share
//! them), `.aupreset` (Audio Units', likewise in `Library/Audio/Presets`)
//! and FastEdit's `.feplugin` (any format's saved state, for formats with
//! no file of their own).

use std::path::{Path, PathBuf};

use crate::{Format, PluginDesc};

/// One preset, as a list shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Preset {
    pub name: String,
    /// Where it sits: the subfolder of a preset folder ("Drums/Rooms"), a
    /// program list's or bank's name; empty for none.
    pub category: String,
    pub kind: PresetKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PresetKind {
    /// Built into the plugin.
    Builtin(BuiltinPreset),
    /// A preset file.
    File(PathBuf),
}

/// How to ask a plugin for one of its own presets.
#[derive(Debug, Clone, PartialEq)]
pub enum BuiltinPreset {
    /// Program `index` of `count`, chosen through the program-change
    /// parameter `param` (VST3).
    Vst3Program { param: u32, index: u32, count: u32 },
    /// A CLAP preset found by preset discovery: `clap_plugin_preset_load`
    /// `from_location(location_kind, location, load_key)`.
    Clap { location_kind: u32, location: Option<String>, load_key: Option<String> },
    /// An Audio Unit factory preset (`AUPreset.presetNumber`).
    Au { number: i32 },
}

pub const VSTPRESET_EXT: &str = "vstpreset";
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const AUPRESET_EXT: &str = "aupreset";
pub const FEPLUGIN_EXT: &str = "feplugin";

const FEPLUGIN_MAGIC: &str = "FastEdit plugin preset";

/// A name made safe for a file or folder name on every system.
pub fn file_name_safe(s: &str) -> String {
    let t: String = s
        .trim()
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    let t = t.trim_end_matches(['.', ' ']).to_string();
    if t.is_empty() { "Preset".to_string() } else { t }
}

fn format_key(f: Format) -> &'static str {
    match f {
        Format::Clap => "clap",
        Format::Vst3 => "vst3",
        Format::Au => "au",
    }
}

// ------------------------------------------------------------------ .feplugin

/// A `.feplugin` file: a few `key = value` lines naming the plugin, a blank
/// line, then the plugin's saved state as it gave it.
pub fn write_feplugin(desc: &PluginDesc, name: &str, state: &[u8]) -> Vec<u8> {
    let one_line = |s: &str| s.replace(['\r', '\n'], " ");
    let mut out = format!(
        "{FEPLUGIN_MAGIC}\nformat = {}\nid = {}\nplugin = {}\nname = {}\n\n",
        format_key(desc.format),
        one_line(&desc.id),
        one_line(&desc.name),
        one_line(name)
    )
    .into_bytes();
    out.extend_from_slice(state);
    out
}

/// What a `.feplugin` file holds.
#[derive(Debug, Clone, PartialEq)]
pub struct FePlugin {
    pub format: String,
    pub id: String,
    pub name: String,
    pub state: Vec<u8>,
}

pub fn read_feplugin(bytes: &[u8]) -> Option<FePlugin> {
    let split = bytes.windows(2).position(|w| w == b"\n\n")?;
    let head = std::str::from_utf8(&bytes[..split]).ok()?;
    let mut lines = head.lines();
    if lines.next()?.trim() != FEPLUGIN_MAGIC {
        return None;
    }
    let mut f = FePlugin { format: String::new(), id: String::new(), name: String::new(), state: bytes[split + 2..].to_vec() };
    for l in lines {
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim().to_string();
        match k.trim() {
            "format" => f.format = v,
            "id" => f.id = v,
            "name" => f.name = v,
            _ => {}
        }
    }
    (!f.format.is_empty() && !f.id.is_empty()).then_some(f)
}

/// Whether a `.feplugin` is for this plugin.
pub fn feplugin_is_for(f: &FePlugin, desc: &PluginDesc) -> bool {
    f.format == format_key(desc.format) && f.id == desc.id
}

// ---------------------------------------------------------------- .vstpreset

/// FastEdit's VST3 state container: `FEV3`, then the component's state and
/// the controller's, each after a little-endian u32 length.
pub fn fev3(comp: &[u8], cont: &[u8]) -> Vec<u8> {
    let mut out = b"FEV3".to_vec();
    out.extend((comp.len() as u32).to_le_bytes());
    out.extend(comp);
    out.extend((cont.len() as u32).to_le_bytes());
    out.extend(cont);
    out
}

/// The component and controller states in an `FEV3` container.
pub fn split_fev3(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let rest = data.strip_prefix(b"FEV3")?;
    let take = |r: &[u8]| -> Option<(Vec<u8>, usize)> {
        let n = u32::from_le_bytes(r.get(..4)?.try_into().ok()?) as usize;
        Some((r.get(4..4 + n)?.to_vec(), 4 + n))
    };
    let (comp, used) = take(rest)?;
    let (cont, _) = take(&rest[used..])?;
    Some((comp, cont))
}

/// A class id as `.vstpreset` files (and the VST3 SDK's `FUID::toString`)
/// write it, from FastEdit's id (the 16 bytes in memory order, as hex). On
/// Windows the SDK lays class ids out as COM GUIDs, so the first three
/// fields are stored little-endian and written swapped; elsewhere the
/// bytes are already in written order.
pub fn canonical_cid(raw_hex: &str) -> Option<String> {
    if raw_hex.len() != 32 || !raw_hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let raw = raw_hex.to_ascii_uppercase();
    if !cfg!(windows) {
        return Some(raw);
    }
    let b: Vec<&str> = (0..16).map(|i| &raw[i * 2..i * 2 + 2]).collect();
    let order = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    Some(order.iter().map(|&i| b[i]).collect())
}

/// What a `.vstpreset` file holds.
#[derive(Debug, Clone, PartialEq)]
pub struct VstPreset {
    /// The class id as written in the file.
    pub cid: String,
    pub comp: Vec<u8>,
    pub cont: Vec<u8>,
}

const VST_HEADER: usize = 48;

/// The class id at the head of a `.vstpreset`, without reading the rest.
pub fn vstpreset_cid(head: &[u8]) -> Option<String> {
    if head.len() < 40 || &head[..4] != b"VST3" {
        return None;
    }
    std::str::from_utf8(&head[8..40]).ok().map(|s| s.to_ascii_uppercase())
}

pub fn read_vstpreset(bytes: &[u8]) -> Option<VstPreset> {
    let cid = vstpreset_cid(bytes)?;
    let list = i64::from_le_bytes(bytes.get(40..48)?.try_into().ok()?) as usize;
    let l = bytes.get(list..)?;
    if l.get(..4)? != b"List" {
        return None;
    }
    let n = i32::from_le_bytes(l.get(4..8)?.try_into().ok()?).max(0) as usize;
    let mut comp = None;
    let mut cont = Vec::new();
    for i in 0..n {
        let e = l.get(8 + i * 20..8 + i * 20 + 20)?;
        let off = i64::from_le_bytes(e[4..12].try_into().ok()?) as usize;
        let size = i64::from_le_bytes(e[12..20].try_into().ok()?) as usize;
        let data = bytes.get(off..off.checked_add(size)?)?.to_vec();
        match &e[..4] {
            b"Comp" => comp = Some(data),
            b"Cont" => cont = data,
            _ => {}
        }
    }
    Some(VstPreset { cid, comp: comp?, cont })
}

/// A `.vstpreset`: header, the component state ("Comp"), the controller
/// state ("Cont"), then the chunk list.
pub fn write_vstpreset(cid: &str, comp: &[u8], cont: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(VST_HEADER + comp.len() + cont.len() + 52);
    out.extend(b"VST3");
    out.extend(1i32.to_le_bytes());
    let mut id = cid.as_bytes().to_vec();
    id.resize(32, b'0');
    out.extend(&id);
    let list_at = (VST_HEADER + comp.len() + cont.len()) as i64;
    out.extend(list_at.to_le_bytes());
    out.extend(comp);
    out.extend(cont);
    out.extend(b"List");
    out.extend(2i32.to_le_bytes());
    for (tag, off, len) in [(b"Comp", VST_HEADER, comp.len()), (b"Cont", VST_HEADER + comp.len(), cont.len())] {
        out.extend(tag);
        out.extend((off as i64).to_le_bytes());
        out.extend((len as i64).to_le_bytes());
    }
    out
}

/// The folders VST3 presets for `vendor`'s `name` live in, the user's own
/// first (where new ones are saved), as the VST3 SDK documents them.
pub fn vst3_preset_folders(vendor: &str, name: &str) -> Vec<PathBuf> {
    let sub = |root: PathBuf| root.join(file_name_safe(vendor)).join(file_name_safe(name));
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let mut roots: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        roots.extend(dirs::document_dir().map(|d| d.join("VST3 Presets")));
        roots.extend(env("APPDATA").map(|d| d.join("VST3 Presets")));
        roots.extend(env("PROGRAMDATA").map(|d| d.join("VST3 Presets")));
    } else if cfg!(target_os = "macos") {
        roots.extend(dirs::home_dir().map(|d| d.join("Library/Audio/Presets")));
        roots.push("/Library/Audio/Presets".into());
    } else {
        roots.extend(dirs::home_dir().map(|d| d.join(".vst3/presets")));
        roots.push("/usr/share/vst3/presets".into());
        roots.push("/usr/local/share/vst3/presets".into());
    }
    roots.into_iter().map(sub).collect()
}

/// Files with extension `ext` under `dir`, a few folders deep, with the
/// subfolder each is in.
fn walk(dir: &Path, ext: &str, depth: usize, rel: &Path, out: &mut Vec<(PathBuf, String)>) {
    if depth > 5 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            let name = p.file_name().map(|n| n.to_owned()).unwrap_or_default();
            walk(&p, ext, depth + 1, &rel.join(name), out);
        } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
            out.push((p, rel.to_string_lossy().replace('\\', "/")));
        }
    }
}

fn read_head(path: &Path, n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut buf = vec![0; n];
    let got = std::fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    buf.truncate(got);
    buf
}

fn stem(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Preset files for `desc`: `.vstpreset` in the standard VST3 folders (for
/// VST3 plugins), `.aupreset` in the standard Audio Unit folders (for Audio
/// Units, macOS), both also in `extra`, and `.feplugin` in `extra`, each
/// folder searched a few levels down and every file checked to be for this
/// plugin.
pub(crate) fn find_files(desc: &PluginDesc, extra: &[PathBuf]) -> Vec<Preset> {
    let mut out: Vec<Preset> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    #[cfg(target_os = "macos")]
    if desc.format == Format::Au {
        for dir in crate::au::preset_folders(&desc.vendor, &desc.name).iter().chain(extra) {
            let mut files = Vec::new();
            walk(dir, AUPRESET_EXT, 0, Path::new(""), &mut files);
            for (p, category) in files {
                if crate::au::aupreset_is_for(&p, &desc.id) && seen.insert(p.clone()) {
                    out.push(Preset { name: stem(&p), category, kind: PresetKind::File(p) });
                }
            }
        }
    }
    if desc.format == Format::Vst3 {
        let ids: Vec<String> = [canonical_cid(&desc.id), Some(desc.id.to_ascii_uppercase())].into_iter().flatten().collect();
        for dir in vst3_preset_folders(&desc.vendor, &desc.name).iter().chain(extra) {
            let mut files = Vec::new();
            walk(dir, VSTPRESET_EXT, 0, Path::new(""), &mut files);
            for (p, category) in files {
                if vstpreset_cid(&read_head(&p, 40)).is_some_and(|c| ids.contains(&c)) && seen.insert(p.clone()) {
                    out.push(Preset { name: stem(&p), category, kind: PresetKind::File(p) });
                }
            }
        }
    }
    for dir in extra {
        let mut files = Vec::new();
        walk(dir, FEPLUGIN_EXT, 0, Path::new(""), &mut files);
        for (p, category) in files {
            // Small header: the state comes after it, so read what's needed.
            let head = read_head(&p, 4096);
            let ok = read_feplugin(&head).or_else(|| std::fs::read(&p).ok().and_then(|b| read_feplugin(&b)));
            if let Some(f) = ok
                && feplugin_is_for(&f, desc)
                && seen.insert(p.clone())
            {
                let name = if f.name.is_empty() { stem(&p) } else { f.name };
                out.push(Preset { name, category, kind: PresetKind::File(p) });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(format: Format) -> PluginDesc {
        PluginDesc {
            format,
            id: "ABCDEF019182FAEB4F6E6A4D53634342".into(),
            name: "Thing".into(),
            vendor: "Maker".into(),
            version: String::new(),
            path: PathBuf::new(),
            is_effect: true,
            features: vec![],
        }
    }

    #[test]
    fn feplugin_round_trip() {
        let d = desc(Format::Clap);
        let bytes = write_feplugin(&d, "Big\nRoom", b"\x00\x01\n\nstate");
        let f = read_feplugin(&bytes).unwrap();
        assert_eq!(f.name, "Big Room");
        assert_eq!(f.state, b"\x00\x01\n\nstate");
        assert!(feplugin_is_for(&f, &d));
        assert!(!feplugin_is_for(&f, &desc(Format::Vst3)));
        assert_eq!(read_feplugin(b"something else\n\n"), None);
    }

    #[test]
    fn vstpreset_round_trip_and_layout() {
        let bytes = write_vstpreset("ABCDEF019182FAEB4F6E6A4D53634342", b"component", b"ctl");
        // Header 48 bytes, then the chunks, then the list.
        assert_eq!(&bytes[..4], b"VST3");
        assert_eq!(i64::from_le_bytes(bytes[40..48].try_into().unwrap()), 48 + 9 + 3);
        let p = read_vstpreset(&bytes).unwrap();
        assert_eq!(p.cid, "ABCDEF019182FAEB4F6E6A4D53634342");
        assert_eq!((p.comp.as_slice(), p.cont.as_slice()), (&b"component"[..], &b"ctl"[..]));
        let (c, k) = split_fev3(&fev3(&p.comp, &p.cont)).unwrap();
        assert_eq!((c, k), (b"component".to_vec(), b"ctl".to_vec()));
    }

    #[test]
    fn class_ids_as_files_write_them() {
        // INLINE_UID(0xABCDEF01, 0x9182FAEB, ...) is held in memory as
        // 01EFCDAB 8291 EBFA ... on Windows (a COM GUID), and written as
        // the four numbers in order.
        let mem = if cfg!(windows) { "01EFCDAB8291EBFA4F6E6A4D53634342" } else { "ABCDEF019182FAEB4F6E6A4D53634342" };
        assert_eq!(canonical_cid(mem).as_deref(), Some("ABCDEF019182FAEB4F6E6A4D53634342"));
        assert_eq!(canonical_cid("xyz"), None);
    }

    #[test]
    fn safe_names() {
        assert_eq!(file_name_safe(" A/B: c? "), "A_B_ c_");
        assert_eq!(file_name_safe("..."), "Preset");
    }

    #[test]
    fn files_found_for_the_right_plugin_only() {
        let dir = std::env::temp_dir().join(format!("fastedit-presets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Rooms")).unwrap();
        let d = desc(Format::Clap);
        std::fs::write(dir.join("Rooms/Hall.feplugin"), write_feplugin(&d, "Hall", b"s")).unwrap();
        let mut other = desc(Format::Clap);
        other.id = "other".into();
        std::fs::write(dir.join("Other.feplugin"), write_feplugin(&other, "Other", b"s")).unwrap();
        let found = find_files(&d, std::slice::from_ref(&dir));
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].name.as_str(), found[0].category.as_str()), ("Hall", "Rooms"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
