//! CLAP preset discovery: asking a module's preset providers what presets
//! there are for one plugin.
//!
//! A module may export a `clap_preset_discovery_factory`. Each provider in
//! it is created with an indexer, to which it declares the file types it
//! reads and the locations its presets are in: inside the plugin, or a file
//! or folder on disk. The host then asks for the presets at each location
//! (`get_metadata`): once for a plugin location, once per matching file
//! for a folder. Each preset comes with a name, a load key (where it is in
//! a file holding several) and the plugins it's for. Loading is the
//! plugin's `preset-load` extension, given the same location and key.
//!
//! This runs plugin code, on the UI thread, and a plugin may have thousands
//! of preset files: the work is capped ([`Limits`]) and whatever was found
//! by then is returned.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clack_extensions::preset_discovery::indexer::IndexerImpl;
use clack_extensions::preset_discovery::metadata_receiver::MetadataReceiverImpl;
use clack_extensions::preset_discovery::preset_data::{FileType, Flags, Location, LocationInfo, Soundpack};
use clack_extensions::preset_discovery::prelude::{PresetDiscoveryFactory, Timestamp, UniversalPluginId};
use clack_extensions::preset_discovery::provider::Provider;
use clack_host::prelude::{HostError, HostInfo, PluginEntry};

use crate::{BuiltinPreset, Preset, PresetKind};

/// `clap_preset_discovery_location_kind`.
pub(crate) const LOCATION_FILE: u32 = 0;
pub(crate) const LOCATION_PLUGIN: u32 = 1;

/// How much work discovery may do before returning what it has.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Presets kept (for this plugin) and presets received (for any).
    pub presets: usize,
    /// Files handed to providers, over all locations.
    pub files: usize,
    /// Folder entries looked at while walking, over all locations.
    pub entries: usize,
    /// Folder depth below a location.
    pub depth: usize,
    /// Wall-clock time for the whole thing.
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { presets: 5000, files: 10_000, entries: 50_000, depth: 6, time: Duration::from_secs(8) }
    }
}

/// What a provider declared while being initialised.
#[derive(Default)]
struct Index {
    /// File extensions it reads, lower case, without the dot.
    exts: Vec<String>,
    /// A file type with no extension was declared (every file matches), or
    /// none at all.
    any_ext: bool,
    locations: Vec<Loc>,
}

#[derive(Debug, Clone, PartialEq)]
struct Loc {
    name: String,
    /// `None`: inside the plugin.
    file: Option<PathBuf>,
}

const MAX_LOCATIONS: usize = 256;

impl IndexerImpl for Index {
    fn declare_filetype(&mut self, file_type: FileType) -> Result<(), HostError> {
        let ext = file_type
            .file_extension
            .map(|e| e.to_string_lossy().trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty());
        match ext {
            Some(e) if !self.exts.contains(&e) => self.exts.push(e),
            Some(_) => {}
            None => self.any_ext = true,
        }
        Ok(())
    }

    fn declare_location(&mut self, location: LocationInfo) -> Result<(), HostError> {
        if self.locations.len() >= MAX_LOCATIONS {
            return Err(HostError::Message("Too many preset locations."));
        }
        let file = match location.location {
            Location::Plugin => None,
            Location::File { path } => {
                let p = path.to_str().map_err(|_| HostError::Message("A preset location must be UTF-8."))?;
                if p.trim().is_empty() {
                    return Err(HostError::Message("An empty preset location."));
                }
                Some(PathBuf::from(p))
            }
        };
        let loc = Loc { name: location.name.to_string_lossy().trim().to_string(), file };
        if !self.locations.contains(&loc) {
            self.locations.push(loc);
        }
        Ok(())
    }

    fn declare_soundpack(&mut self, _soundpack: Soundpack) -> Result<(), HostError> {
        Ok(())
    }
}

impl Index {
    fn matches(&self, path: &Path) -> bool {
        if self.any_ext || self.exts.is_empty() {
            return true;
        }
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| self.exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
    }
}

/// One preset as a provider described it.
#[derive(Debug, Clone, Default, PartialEq)]
struct Found {
    name: String,
    key: Option<String>,
    /// (abi, id) pairs.
    ids: Vec<(String, String)>,
}

/// Collects what one `get_metadata` call reports.
struct Receiver {
    found: Vec<Found>,
    /// How many more presets will be accepted.
    room: usize,
    /// The last `begin_preset` was accepted (later calls describe it).
    open: bool,
}

impl Receiver {
    fn new(room: usize) -> Self {
        Receiver { found: Vec::new(), room, open: false }
    }

    fn current(&mut self) -> Option<&mut Found> {
        if self.open { self.found.last_mut() } else { None }
    }
}

fn text(s: &CStr) -> String {
    s.to_string_lossy().trim().to_string()
}

impl MetadataReceiverImpl for Receiver {
    fn on_error(&mut self, _error_code: i32, _error_message: Option<&CStr>) {
        // A file it couldn't read: skipped.
    }

    fn begin_preset(&mut self, name: Option<&CStr>, load_key: Option<&CStr>) -> Result<(), HostError> {
        if self.found.len() >= self.room {
            self.open = false;
            return Err(HostError::Message("Enough presets."));
        }
        self.found.push(Found {
            name: name.map(text).unwrap_or_default(),
            key: load_key.map(|k| k.to_string_lossy().into_owned()).filter(|k| !k.is_empty()),
            ids: Vec::new(),
        });
        self.open = true;
        Ok(())
    }

    fn add_plugin_id(&mut self, plugin_id: UniversalPluginId) {
        if let Some(f) = self.current() {
            f.ids.push((text(plugin_id.abi), text(plugin_id.id)));
        }
    }

    fn set_soundpack_id(&mut self, _soundpack_id: &CStr) {}
    fn set_flags(&mut self, _flags: Flags) {}
    fn add_creator(&mut self, _creator: &CStr) {}
    fn set_description(&mut self, _description: &CStr) {}
    fn set_timestamps(&mut self, _creation_time: Option<Timestamp>, _modification_time: Option<Timestamp>) {}
    fn add_feature(&mut self, _feature: &CStr) {}
    fn add_extra_info(&mut self, _key: &CStr, _value: &CStr) {}
}

/// Whether a preset is for `plugin_id`: it names it (as a CLAP id), or it
/// names no plugin at all and the module holds only the one plugin.
fn is_for(ids: &[(String, String)], plugin_id: &str, sole: bool) -> bool {
    if ids.is_empty() {
        return sole;
    }
    ids.iter().any(|(abi, id)| abi.eq_ignore_ascii_case("clap") && id == plugin_id)
}

/// Files under `dir` a provider may read, sorted, with the subfolder each
/// is in ("Bass/Soft", "" for the folder itself). Stops at `limits`.
fn walk(dir: &Path, index: &Index, limits: &Limits, budget: &mut Budget, out: &mut Vec<(PathBuf, String)>) {
    fn go(dir: &Path, rel: &str, depth: usize, index: &Index, limits: &Limits, budget: &mut Budget, out: &mut Vec<(PathBuf, String)>) {
        if depth > limits.depth || budget.spent(limits) {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries = Vec::new();
        for e in rd.flatten() {
            budget.entries += 1;
            if budget.entries > limits.entries {
                break;
            }
            entries.push(e);
        }
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if budget.spent(limits) || out.len() >= limits.files {
                return;
            }
            let path = e.path();
            // Not following links into folders: no loops.
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                let name = e.file_name().to_string_lossy().into_owned();
                let sub = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                go(&path, &sub, depth + 1, index, limits, budget, out);
            } else if index.matches(&path) && path.is_file() {
                out.push((path, rel.to_string()));
            }
        }
    }
    go(dir, "", 0, index, limits, budget, out);
}

/// Work done so far, against [`Limits`].
struct Budget {
    start: Instant,
    entries: usize,
}

impl Budget {
    fn spent(&self, limits: &Limits) -> bool {
        self.entries > limits.entries || self.start.elapsed() > limits.time
    }
}

/// One preset found, before categories are settled.
struct Hit {
    preset: Found,
    /// Index into this provider run's locations (made unique over providers).
    location: usize,
    location_name: String,
    kind: u32,
    /// The file it's in (file locations).
    file: Option<String>,
    /// Subfolder below the location.
    folder: String,
    /// The file holds more than one preset: its name.
    bank: Option<String>,
}

/// The presets for plugin `plugin_id` that `entry`'s preset providers know
/// about. `sole` = the module holds only this plugin (presets that name no
/// plugin are then taken to be for it).
pub(crate) fn discover(entry: &PluginEntry, host: &HostInfo, plugin_id: &str, sole: bool, limits: Limits) -> Vec<Preset> {
    let Some(factory) = entry.get_factory::<PresetDiscoveryFactory>() else { return Vec::new() };
    let mut budget = Budget { start: Instant::now(), entries: 0 };
    let mut hits: Vec<Hit> = Vec::new();
    let mut received = 0usize;
    let mut files_done = 0usize;
    let mut location_names: Vec<String> = Vec::new();
    let ids: Vec<CString> = factory.provider_descriptors().filter_map(|d| d.id().map(CStr::to_owned)).collect();
    'providers: for id in ids {
        if budget.spent(&limits) || hits.len() >= limits.presets {
            break;
        }
        let Ok(mut provider) = Provider::instantiate(Index::default(), entry, &id, host) else { continue };
        let locations = provider.indexer().locations.clone();
        for loc in locations {
            let at = location_names.len();
            location_names.push(loc.name.clone());
            // (location kind, the path given to the provider, subfolder)
            let mut todo: Vec<(Option<PathBuf>, String)> = Vec::new();
            match &loc.file {
                None => todo.push((None, String::new())),
                Some(p) if p.is_dir() => {
                    let mut files = Vec::new();
                    walk(p, provider.indexer(), &limits, &mut budget, &mut files);
                    todo.extend(files.into_iter().map(|(f, rel)| (Some(f), rel)));
                }
                Some(p) if p.is_file() => todo.push((Some(p.clone()), String::new())),
                Some(_) => continue,
            }
            for (file, folder) in todo {
                if budget.spent(&limits) || hits.len() >= limits.presets || received >= limits.presets * 4 {
                    // Dropping the provider (at the end of the loop) destroys it.
                    break 'providers;
                }
                let path_c = match &file {
                    None => None,
                    Some(f) => {
                        if files_done >= limits.files {
                            break 'providers;
                        }
                        files_done += 1;
                        match f.to_str().and_then(|s| CString::new(s).ok()) {
                            Some(c) => Some(c),
                            None => continue,
                        }
                    }
                };
                let location = match &path_c {
                    None => Location::Plugin,
                    Some(c) => Location::File { path: c.as_c_str() },
                };
                let mut rx = Receiver::new(limits.presets * 4 - received);
                provider.get_metadata(location, &mut rx);
                received += rx.found.len();
                let several = rx.found.len() > 1;
                let file_text = file.as_ref().and_then(|f| f.to_str()).map(str::to_string);
                let bank = (several && file.is_some()).then(|| file.as_deref().map(stem).unwrap_or_default());
                for (k, mut f) in rx.found.into_iter().enumerate() {
                    if !is_for(&f.ids, plugin_id, sole) || hits.len() >= limits.presets {
                        continue;
                    }
                    if f.name.is_empty() {
                        f.name = match (&file, several) {
                            (Some(p), false) => stem(p),
                            _ => f.key.clone().filter(|k| k.len() <= 64).unwrap_or_else(|| format!("Preset {}", k + 1)),
                        };
                    }
                    hits.push(Hit {
                        preset: f,
                        location: at,
                        location_name: loc.name.clone(),
                        kind: if file.is_some() { LOCATION_FILE } else { LOCATION_PLUGIN },
                        file: file_text.clone(),
                        folder: folder.clone(),
                        bank: bank.clone().filter(|b| !b.is_empty()),
                    });
                }
            }
        }
    }
    finish(hits)
}

fn stem(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().trim().to_string()).unwrap_or_default()
}

/// Categories, duplicates dropped. The location's name is part of the
/// category only when presets came from more than one location (one
/// location's name, "Factory presets", on every entry says nothing); then
/// the subfolder and, for a file holding several, the file's name.
fn finish(hits: Vec<Hit>) -> Vec<Preset> {
    let mut names: Vec<&str> = hits.iter().map(|h| h.location_name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let several_locations = {
        let mut at: Vec<usize> = hits.iter().map(|h| h.location).collect();
        at.sort_unstable();
        at.dedup();
        at.len() > 1 && names.len() > 1
    };
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(hits.len());
    for h in &hits {
        if !seen.insert((h.kind, h.file.clone(), h.preset.key.clone(), h.preset.name.clone())) {
            continue;
        }
        let mut parts: Vec<&str> = Vec::new();
        if several_locations && !h.location_name.is_empty() {
            parts.push(&h.location_name);
        }
        if !h.folder.is_empty() {
            parts.push(&h.folder);
        }
        if let Some(b) = &h.bank {
            parts.push(b);
        }
        out.push(Preset {
            name: h.preset.name.clone(),
            category: parts.join("/"),
            kind: PresetKind::Builtin(BuiltinPreset::Clap {
                location_kind: h.kind,
                location: h.file.clone(),
                load_key: h.preset.key.clone(),
            }),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn presets_for_this_plugin_only() {
        assert!(is_for(&ids(&[("clap", "a.b"), ("vst3", "X")]), "a.b", false));
        assert!(is_for(&ids(&[("CLAP", "a.b")]), "a.b", false));
        assert!(!is_for(&ids(&[("clap", "a.c")]), "a.b", true));
        assert!(!is_for(&ids(&[("vst3", "a.b")]), "a.b", true));
        // Naming no plugin: only when the module has one.
        assert!(is_for(&[], "a.b", true));
        assert!(!is_for(&[], "a.b", false));
    }

    #[test]
    fn file_types_match_extensions() {
        let mut i = Index::default();
        assert!(i.matches(Path::new("x.anything")), "nothing declared: every file");
        i.exts.push("fxp".into());
        assert!(i.matches(Path::new("a/B.FXP")));
        assert!(!i.matches(Path::new("a/b.txt")));
        assert!(!i.matches(Path::new("a/fxp")));
        i.any_ext = true;
        assert!(i.matches(Path::new("a/b.txt")));
    }

    #[test]
    fn receiver_stops_when_full_and_ignores_strays() {
        let mut r = Receiver::new(2);
        r.add_plugin_id(UniversalPluginId { abi: c"clap", id: c"stray" });
        assert!(r.begin_preset(Some(c" One "), Some(c"1")).is_ok());
        r.add_plugin_id(UniversalPluginId { abi: c"clap", id: c"x" });
        assert!(r.begin_preset(None, None).is_ok());
        assert!(r.begin_preset(Some(c"Three"), Some(c"3")).is_err());
        // Describes the refused preset: must not land on the last one.
        r.add_plugin_id(UniversalPluginId { abi: c"clap", id: c"y" });
        assert_eq!(r.found.len(), 2);
        assert_eq!(r.found[0], Found { name: "One".into(), key: Some("1".into()), ids: ids(&[("clap", "x")]) });
        assert_eq!(r.found[1], Found::default());
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fastedit-clap-presets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn walking_finds_matching_files_with_subfolders_and_stops_at_the_limits() {
        let d = tmp("walk");
        std::fs::create_dir_all(d.join("Bass/Soft")).unwrap();
        std::fs::create_dir_all(d.join("a/b/c/d")).unwrap();
        for f in ["Lead.fxp", "notes.txt", "Bass/Big.fxp", "Bass/Soft/Sub.FXP", "a/b/c/d/Deep.fxp"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        let index = Index { exts: vec!["fxp".into()], ..Default::default() };
        let mut limits = Limits::default();
        let mut out = Vec::new();
        walk(&d, &index, &limits, &mut Budget { start: Instant::now(), entries: 0 }, &mut out);
        let got: Vec<(String, String)> =
            out.iter().map(|(p, rel)| (p.file_name().unwrap().to_string_lossy().into_owned(), rel.clone())).collect();
        let want = [("Big.fxp", "Bass"), ("Sub.FXP", "Bass/Soft"), ("Lead.fxp", "")];
        assert_eq!(got[..3], want.map(|(a, b)| (a.to_string(), b.to_string())));
        assert_eq!(got.len(), 4, "{got:?}");
        // Depth and file count limits.
        limits.depth = 2;
        let mut out = Vec::new();
        walk(&d, &index, &limits, &mut Budget { start: Instant::now(), entries: 0 }, &mut out);
        assert_eq!(out.len(), 3);
        limits.files = 1;
        let mut out = Vec::new();
        walk(&d, &index, &limits, &mut Budget { start: Instant::now(), entries: 0 }, &mut out);
        assert_eq!(out.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn hit(name: &str, location: usize, loc_name: &str, folder: &str, bank: Option<&str>) -> Hit {
        Hit {
            preset: Found { name: name.into(), key: Some(name.to_lowercase()), ids: Vec::new() },
            location,
            location_name: loc_name.into(),
            kind: LOCATION_FILE,
            file: Some(format!("{loc_name}/{folder}/{}", bank.unwrap_or(name))),
            folder: folder.into(),
            bank: bank.map(str::to_string),
        }
    }

    #[test]
    fn categories_read_well() {
        // One location: its name is left out.
        let one = finish(vec![hit("A", 0, "Factory", "Bass", None), hit("B", 0, "Factory", "", Some("Bank 1"))]);
        let cats: Vec<&str> = one.iter().map(|p| p.category.as_str()).collect();
        assert_eq!(cats, ["Bass", "Bank 1"]);
        // Two: it's the first part.
        let two = finish(vec![hit("A", 0, "Factory", "Bass", None), hit("B", 1, "User", "", None)]);
        let cats: Vec<&str> = two.iter().map(|p| p.category.as_str()).collect();
        assert_eq!(cats, ["Factory/Bass", "User"]);
        // Duplicates (the same file reached twice) once.
        let dup = finish(vec![hit("A", 0, "F", "", None), hit("A", 0, "F", "", None)]);
        assert_eq!(dup.len(), 1);
        assert_eq!(
            dup[0].kind,
            PresetKind::Builtin(BuiltinPreset::Clap {
                location_kind: LOCATION_FILE,
                location: Some("F//A".into()),
                load_key: Some("a".into())
            })
        );
    }
}
