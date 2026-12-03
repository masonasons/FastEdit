//! Finding plugins.
//!
//! Plugin folders are walked for `.clap` and `.vst3` modules, and each one is
//! loaded far enough to ask what is inside it. That means running other
//! people's initialisation code, which may crash or hang, so each module is
//! looked at in a child process: the app runs itself with
//! [`SCAN_ARG`]` <path>` ([`scan_in_child`]), the child calls
//! [`scan_child_main`], and the parent reads the result back, killing the
//! child if it takes too long. What's found is kept in a [`ScanCache`]
//! (keyed by path, modified time and size), so only new or changed modules
//! are loaded on the next scan.
//!
//! A module that fails is recorded with its reason (and not retried until
//! it changes); folders normally contain a good deal that isn't a plugin.
//!
//! Audio Units (macOS) aren't files: the pseudo folder [`AU_FOLDER`]
//! (listed by [`default_folders`] on macOS) stands for all of them and
//! expands into one pseudo module per component (see the `au` module), each
//! scanned in a child process and cached by the component's version.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Error, PluginDesc, au, failed};

pub use crate::au::FOLDER as AU_FOLDER;

/// The command-line argument the app treats as "scan this module and print
/// what's in it": `fastedit --scan-plugin <path>`.
pub const SCAN_ARG: &str = "--scan-plugin";

/// Marks the child's result line, so whatever a plugin prints to stdout
/// while loading doesn't get in the way.
const MARK: &str = "FASTEDIT-SCAN-RESULT ";

/// How deep folders are walked: plugin folders nest a few levels at most,
/// and a limit is what stops a link loop turning a scan into a hang.
const MAX_DEPTH: usize = 6;

/// Where plugins are normally installed on this system (the folders that
/// exist), plus each folder in `CLAP_PATH`, and on macOS the pseudo folder
/// [`AU_FOLDER`] for the Audio Units.
pub fn default_folders() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    if cfg!(windows) {
        if let Some(common) = env("COMMONPROGRAMFILES") {
            out.push(common.join("CLAP"));
            out.push(common.join("VST3"));
        }
        if let Some(local) = env("LOCALAPPDATA") {
            out.push(local.join("Programs").join("Common").join("CLAP"));
            out.push(local.join("Programs").join("Common").join("VST3"));
        }
    } else if cfg!(target_os = "macos") {
        out.push("/Library/Audio/Plug-Ins/CLAP".into());
        out.push("/Library/Audio/Plug-Ins/VST3".into());
        if let Some(home) = env("HOME") {
            out.push(home.join("Library/Audio/Plug-Ins/CLAP"));
            out.push(home.join("Library/Audio/Plug-Ins/VST3"));
        }
    } else {
        if let Some(home) = env("HOME") {
            out.push(home.join(".clap"));
            out.push(home.join(".vst3"));
        }
        out.push("/usr/lib/clap".into());
        out.push("/usr/local/lib/clap".into());
        out.push("/usr/lib/vst3".into());
        out.push("/usr/local/lib/vst3".into());
    }
    if let Some(paths) = std::env::var_os("CLAP_PATH") {
        out.extend(std::env::split_paths(&paths).filter(|p| !p.as_os_str().is_empty()));
    }
    let mut seen = Vec::new();
    out.retain(|p| p.is_dir() && !seen.contains(p) && {
        seen.push(p.clone());
        true
    });
    if cfg!(target_os = "macos") {
        out.push(AU_FOLDER.into());
    }
    out
}

fn module_kind(path: &Path) -> Option<crate::Format> {
    if au::is_module(path) {
        return Some(crate::Format::Au);
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "clap" => Some(crate::Format::Clap),
        "vst3" => Some(crate::Format::Vst3),
        _ => None,
    }
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if module_kind(&p).is_some() {
            // A file, or a bundle folder: not descended into either way.
            out.push(p);
        } else if p.is_dir() {
            walk(&p, depth + 1, out);
        }
    }
}

/// Every `.clap` and `.vst3` module in `folders` and the folders below them,
/// sorted, each once. [`AU_FOLDER`] gives every Audio Unit effect's pseudo
/// module (none off macOS); a module may also be given itself.
pub fn find_modules(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for f in folders {
        if au::is_folder(f) {
            out.extend(au::list());
        } else if module_kind(f).is_some() {
            out.push(f.clone());
        } else {
            walk(f, 0, &mut out);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Load the module at `path` in this process and list the effects in it
/// (instruments left out); for an Audio Unit pseudo module, open the
/// component to check it works. This runs the plugin's code: in the app,
/// call it only in the child process ([`scan_child_main`]).
pub fn scan_one(path: &Path) -> Result<Vec<PluginDesc>, Error> {
    match module_kind(path) {
        Some(crate::Format::Clap) => crate::clap::scan(path),
        Some(crate::Format::Vst3) => crate::vst3::scan(path),
        #[cfg(target_os = "macos")]
        Some(crate::Format::Au) => au::scan(path),
        #[cfg(not(target_os = "macos"))]
        Some(crate::Format::Au) => Err(Error::NotSupported("Audio Units are only available on macOS.".into())),
        None => Err(failed(format!("{} is not a CLAP or VST3 plugin.", path.display()))),
    }
}

#[derive(Serialize, Deserialize)]
enum ChildResult {
    Ok(Vec<PluginDesc>),
    Err(String),
}

/// The child process's whole job: scan `path`, print the result to stdout
/// as one marked line of JSON, and return the exit code. Call it from
/// `main` when the arguments are [`SCAN_ARG`]` <path>`, before any UI
/// starts, and exit with what it returns.
pub fn scan_child_main(path: &Path) -> i32 {
    #[cfg(windows)]
    {
        // A crashing plugin must not put up a dialog nobody will see: let
        // the process just die, so the parent can report it.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetErrorMode(mode: u32) -> u32;
        }
        // SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX
        unsafe { SetErrorMode(0x0001 | 0x0002 | 0x8000) };
    }
    let r = match std::panic::catch_unwind(|| scan_one(path)) {
        Ok(Ok(v)) => ChildResult::Ok(v),
        Ok(Err(e)) => ChildResult::Err(e.to_string()),
        Err(_) => ChildResult::Err(format!("{} could not be scanned.", path.display())),
    };
    let json = serde_json::to_string(&r).unwrap_or_else(|_| "null".into());
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let ok = writeln!(out, "\n{MARK}{json}").is_ok() && out.flush().is_ok();
    drop(out);
    // Some plugins crash on the way out unless their module is shut down.
    crate::shutdown();
    if ok { 0 } else { 1 }
}

/// Scan `path` in a child process: this program run with
/// [`SCAN_ARG`]` <path>`. A child still going after `timeout` is killed.
pub fn scan_in_child(path: &Path, timeout: Duration) -> Result<Vec<PluginDesc>, Error> {
    let exe = std::env::current_exe().map_err(|e| failed(format!("Can't find FastEdit itself to scan plugins: {e}.")))?;
    let mut cmd = Command::new(exe);
    cmd.arg(SCAN_ARG).arg(path);
    scan_with_command(cmd, timeout)
}

/// Run `cmd` (which must end up calling [`scan_child_main`]) and collect
/// its result, killing it after `timeout`.
pub fn scan_with_command(mut cmd: Command, timeout: Duration) -> Result<Vec<PluginDesc>, Error> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flashing up for each module.
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| failed(format!("The plugin scanner could not start: {e}.")))?;
    let mut stdout = child.stdout.take().ok_or_else(|| failed("The plugin scanner has no output."))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stdout.read_to_end(&mut s);
        let _ = tx.send(s);
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // A plugin that started a process of its own may hold the pipe open:
    // don't wait on it for long.
    let out = rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    let text = String::from_utf8_lossy(&out);
    let line = text.lines().rev().find_map(|l| l.strip_prefix(MARK));
    match (line.and_then(|l| serde_json::from_str::<ChildResult>(l).ok()), status) {
        (Some(ChildResult::Ok(v)), _) => Ok(v),
        (Some(ChildResult::Err(e)), _) => Err(failed(e)),
        (None, None) => Err(failed(format!("It took more than {} seconds to load and was skipped.", timeout.as_secs()))),
        (None, Some(s)) => Err(failed(match s.code() {
            Some(c) => format!("It crashed while loading (exit code {c:#x})."),
            None => "It crashed while loading.".to_string(),
        })),
    }
}

/// What a scan knew about one module.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub path: PathBuf,
    /// The module's library: modified time (ns since 1970) and size. For an
    /// Audio Unit: the component's version, and 0.
    pub modified: u64,
    pub size: u64,
    pub plugins: Vec<PluginDesc>,
    /// Why it couldn't be scanned, if it couldn't.
    pub error: Option<String>,
}

/// Scan results by module, saved between runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScanCache {
    pub entries: Vec<CacheEntry>,
}

/// The file that changes when a module is updated: its library, for bundles.
fn library_of(module: &Path) -> PathBuf {
    if module.is_file() {
        return module.to_path_buf();
    }
    match module_kind(module) {
        Some(crate::Format::Vst3) => crate::vst3_binary(module).unwrap_or_else(|| module.to_path_buf()),
        // A macOS .clap bundle.
        _ => crate::vst3::module::candidates(module, crate::vst3::module::Os::MacOs, "")
            .into_iter()
            .find(|p| p.is_file())
            .unwrap_or_else(|| module.to_path_buf()),
    }
}

fn stamp(module: &Path) -> (u64, u64) {
    if au::is_module(module) {
        // The component's version: there's no file to look at.
        #[cfg(target_os = "macos")]
        return au::stamp(module);
        #[cfg(not(target_os = "macos"))]
        return (0, 0);
    }
    let Ok(m) = std::fs::metadata(library_of(module)) else { return (0, 0) };
    let t = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64);
    (t, m.len())
}

impl ScanCache {
    /// The entry for `module`, if it was scanned as it is now.
    pub fn fresh(&self, module: &Path) -> Option<&CacheEntry> {
        let (modified, size) = stamp(module);
        self.entries.iter().find(|e| e.path == module && e.modified == modified && e.size == size)
    }

    pub fn insert(&mut self, entry: CacheEntry) {
        self.entries.retain(|e| e.path != entry.path);
        self.entries.push(entry);
        self.entries.sort_by(|a, b| a.path.cmp(&b.path));
    }

    /// Every plugin in the cache, by module path.
    pub fn plugins(&self) -> Vec<PluginDesc> {
        self.entries.iter().flat_map(|e| e.plugins.iter().cloned()).collect()
    }
}

/// The cache at `path`; empty if it's missing or unreadable.
pub fn load_cache(path: &Path) -> ScanCache {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Write the cache (to a temporary file first, then into place).
pub fn save_cache(path: &Path, cache: &ScanCache) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(cache).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

/// What [`scan`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanReport {
    /// Every plugin in the folders, by module path.
    pub plugins: Vec<PluginDesc>,
    /// Modules that couldn't be scanned, and why.
    pub failures: Vec<(PathBuf, String)>,
    /// Modules loaded this time (the rest came from the cache).
    pub scanned: usize,
}

/// Find every module in `folders` and list its plugins, from `cache` where
/// a module hasn't changed and through `scanner` where it has (or is new);
/// the cache is updated, and modules no longer there are dropped from it.
/// In the app `scanner` is `|p| scan_in_child(p, timeout)`. `progress` is
/// told (index, count, module) before each module.
pub fn scan(
    folders: &[PathBuf],
    cache: &mut ScanCache,
    mut scanner: impl FnMut(&Path) -> Result<Vec<PluginDesc>, Error>,
    mut progress: impl FnMut(usize, usize, &Path),
) -> ScanReport {
    let modules = find_modules(folders);
    cache.entries.retain(|e| modules.contains(&e.path));
    let mut report = ScanReport::default();
    for (i, m) in modules.iter().enumerate() {
        progress(i, modules.len(), m);
        let entry = match cache.fresh(m) {
            Some(e) => e.clone(),
            None => {
                report.scanned += 1;
                let (modified, size) = stamp(m);
                let r = scanner(m);
                let e = CacheEntry {
                    path: m.clone(),
                    modified,
                    size,
                    error: r.as_ref().err().map(|e| e.to_string()),
                    plugins: r.unwrap_or_default(),
                };
                cache.insert(e.clone());
                e
            }
        };
        report.plugins.extend(entry.plugins);
        if let Some(err) = entry.error {
            report.failures.push((m.clone(), err));
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fastedit-scan-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn modules_found_in_nested_folders_and_bundles_not_entered() {
        let d = tmp("walk");
        std::fs::create_dir_all(d.join("Vendor/Sub")).unwrap();
        std::fs::write(d.join("Vendor/Sub/A.clap"), b"").unwrap();
        std::fs::write(d.join("B.VST3"), b"").unwrap();
        std::fs::write(d.join("readme.txt"), b"").unwrap();
        std::fs::create_dir_all(d.join("C.vst3/Contents/x86_64-win")).unwrap();
        std::fs::write(d.join("C.vst3/Contents/x86_64-win/C.vst3"), b"").unwrap();
        let found = find_modules(&[d.clone(), d.join("Vendor")]);
        assert_eq!(found, vec![d.join("B.VST3"), d.join("C.vst3"), d.join("Vendor/Sub/A.clap")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cache_skips_unchanged_modules_and_rescans_changed_ones() {
        let d = tmp("cache");
        let m = d.join("X.clap");
        std::fs::write(&m, b"one").unwrap();
        let desc = |name: &str| PluginDesc {
            format: crate::Format::Clap,
            id: "x".into(),
            name: name.into(),
            vendor: String::new(),
            version: String::new(),
            path: m.clone(),
            is_effect: true,
            features: vec![],
        };
        let mut cache = ScanCache::default();
        let mut calls = 0;
        let r = scan(&[d.clone()], &mut cache, |_| {
            calls += 1;
            Ok(vec![desc("First")])
        }, |_, _, _| {});
        assert_eq!((r.scanned, r.plugins.len(), calls), (1, 1, 1));
        // Saved and loaded again: nothing to rescan.
        let file = d.join("cache.json");
        save_cache(&file, &cache).unwrap();
        let mut cache = load_cache(&file);
        let r = scan(&[d.clone()], &mut cache, |_| panic!("rescanned"), |_, _, _| {});
        assert_eq!((r.scanned, r.plugins[0].name.as_str()), (0, "First"));
        // The module changes size: scanned again; a failure is recorded.
        std::fs::write(&m, b"two!").unwrap();
        let r = scan(&[d.clone()], &mut cache, |_| Err(failed("broken")), |_, _, _| {});
        assert_eq!(r.scanned, 1);
        assert_eq!(r.failures, vec![(m.clone(), "broken".to_string())]);
        assert!(r.plugins.is_empty());
        // Gone: dropped from the cache.
        std::fs::remove_file(&m).unwrap();
        scan(&[d.clone()], &mut cache, |_| unreachable!(), |_, _, _| {});
        assert!(cache.entries.is_empty());
        assert_eq!(load_cache(&d.join("missing.json")), ScanCache::default());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn not_a_plugin() {
        assert!(scan_one(Path::new("nothing.dll")).is_err());
        assert!(scan_one(Path::new("/no/such/thing.clap")).is_err());
    }

    #[test]
    fn audio_units_are_pseudo_modules() {
        let m = PathBuf::from("Audio Units/aufx:dely:appl/Apple: AUDelay");
        assert_eq!(module_kind(&m), Some(crate::Format::Au));
        // Given itself, a pseudo module is kept as it is.
        assert_eq!(find_modules(std::slice::from_ref(&m)), vec![m.clone()]);
        // The pseudo folder: every component on macOS, nothing elsewhere.
        let all = find_modules(&[PathBuf::from(AU_FOLDER)]);
        assert!(all.iter().all(|p| module_kind(p) == Some(crate::Format::Au)));
        assert_eq!(default_folders().contains(&PathBuf::from(AU_FOLDER)), cfg!(target_os = "macos"));
        if cfg!(target_os = "macos") {
            // Apple's own effects are always there.
            assert!(all.iter().any(|p| p.to_string_lossy().contains("aufx:dely:appl")), "{all:?}");
        } else {
            assert!(all.is_empty());
            assert!(scan_one(&m).is_err());
            assert_eq!(stamp(&m), (0, 0));
        }
    }
}
