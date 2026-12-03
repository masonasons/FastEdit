//! Hosted VST3 and CLAP plugins: the ones found (kept in the scan cache,
//! `<config>/plugins.json`), scanning for them, the Effects > Plugins menu,
//! and each plugin's remembered state.
//!
//! Scanning loads plugin code, so every module is loaded in a child
//! process (`fastedit --scan-plugin <path>`, see `main`): one that crashes
//! or hangs is reported and skipped instead of taking FastEdit down.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fastedit_plugins::{PluginDesc, ScanCache};
use wxdragon::prelude::*;

use crate::ids;
use crate::state::with;

/// A module still loading after this long is killed and skipped.
const SCAN_TIMEOUT: Duration = Duration::from_secs(30);

/// Marks a module whose scan was cancelled (not kept in the cache).
const CANCELLED: &str = "Scan cancelled.";

thread_local! {
    /// The plugins found, sorted by name; loaded from the cache on first use.
    static LIST: RefCell<Option<Vec<PluginDesc>>> = const { RefCell::new(None) };
    /// How many plugin items the Plugins menu holds now (0: the "none
    /// found" placeholder).
    static IN_MENU: Cell<usize> = const { Cell::new(0) };
}

fn cache_path() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join("plugins.json"))
}

/// Every plugin in `cache`, sorted by name then format, each (format, id)
/// once.
fn sorted(cache: &ScanCache) -> Vec<PluginDesc> {
    let mut v = cache.plugins();
    v.sort_by(|a, b| {
        a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.format.cmp(&b.format)).then(a.path.cmp(&b.path))
    });
    let mut seen = HashSet::new();
    v.retain(|p| seen.insert((p.format, p.id.clone())));
    v
}

/// The plugins found by the last scan, as the Plugins menu lists them.
pub fn list() -> Vec<PluginDesc> {
    LIST.with(|l| {
        l.borrow_mut()
            .get_or_insert_with(|| cache_path().map(|p| sorted(&fastedit_plugins::load_cache(&p))).unwrap_or_default())
            .clone()
    })
}

/// The keyboard command id for a plugin: format and the plugin's own id,
/// so a shortcut stays with it through rescans and updates.
pub fn command_id(p: &PluginDesc) -> String {
    format!("plugin:{}:{}", p.format.name().to_ascii_lowercase(), p.id)
}

/// Where plugins are looked for: the standard folders and the user's.
pub fn folders(extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = fastedit_plugins::default_folders();
    for f in extra {
        if !out.contains(f) {
            out.push(f.clone());
        }
    }
    out
}

/// A menu item's text: "TAL Reverb 4 (VST3)", with `&` kept literal.
fn menu_text(p: &PluginDesc) -> String {
    p.label().replace('&', "&&")
}

/// Add the plugin items to the Plugins menu (after its scan items).
pub fn fill_menu(menu: &Menu) {
    let list = list();
    if list.is_empty() {
        menu.append(ids::NO_PLUGINS, "No plugins found yet", "", ItemKind::Normal);
        menu.enable_item(ids::NO_PLUGINS, false);
    }
    let max = (ids::PLUGIN_LAST - ids::PLUGIN_BASE + 1) as usize;
    for (i, p) in list.iter().take(max).enumerate() {
        let id = ids::PLUGIN_BASE + i as i32;
        let text = crate::state::menu_label(id, &menu_text(p));
        let help = if p.vendor.is_empty() { String::new() } else { format!("By {}", p.vendor) };
        menu.append(id, &text, &help, ItemKind::Normal);
    }
    IN_MENU.with(|n| n.set(list.len().min(max)));
}

/// Swap the Plugins menu's items for the current list.
fn refresh_menu() {
    let Some(frame) = with(|s| s.frame) else { return };
    let Some(bar) = frame.get_menu_bar() else { return };
    let Some((_, menu)) = bar.find_item_and_menu(ids::PLUGIN_SCAN) else { return };
    let old = IN_MENU.with(Cell::get);
    if old == 0 {
        menu.delete(ids::NO_PLUGINS);
    }
    for i in 0..old {
        menu.delete(ids::PLUGIN_BASE + i as i32);
    }
    fill_menu(&menu);
    with(|s| s.relabel_menus());
}

/// The module's file name, for progress and reports.
fn short(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// Effects > Plugins > Scan for Plugins (new and changed modules) or, with
/// `full`, Rescan All Plugins (forgets the cache, so plugins that failed
/// before are tried again).
pub fn scan_now(full: bool) {
    let Some(extra) = with(|s| s.settings.plugin_folders.clone()) else { return };
    let Some(path) = cache_path() else {
        with(|s| s.say("There's no settings folder to keep the plugin list in"));
        return;
    };
    let folders = folders(&extra);
    let old = fastedit_plugins::load_cache(&path);
    let before: HashSet<String> = sorted(&old).iter().map(command_id).collect();
    let failed_before: HashSet<PathBuf> =
        if full { HashSet::new() } else { old.entries.iter().filter(|e| e.error.is_some()).map(|e| e.path.clone()).collect() };
    let mut cache = if full { ScanCache::default() } else { old };
    with(|s| s.say("Scanning for plugins"));
    let title = if full { "Rescanning All Plugins" } else { "Scanning for Plugins" };
    let (report, mut cache, cancelled) = crate::progress::run(title, move |p| {
        p.set_stage("Looking for plugins");
        let report = fastedit_plugins::scan(
            &folders,
            &mut cache,
            |m| {
                if p.is_cancelled() {
                    return Err(fastedit_plugins::Error::Failed(CANCELLED.into()));
                }
                fastedit_plugins::scan_in_child(m, SCAN_TIMEOUT)
            },
            |i, n, m| {
                p.set_total(n as u64);
                p.set_done(i as u64);
                p.set_stage(&format!("Loading {}", short(m)));
                // Waits here while paused.
                let _ = p.check();
            },
        );
        let cancelled = p.is_cancelled();
        p.finish();
        (report, cache, cancelled)
    });
    // Modules a cancel skipped are scanned next time, not marked as failed.
    cache.entries.retain(|e| e.error.as_deref() != Some(CANCELLED));
    if let Err(e) = fastedit_plugins::save_cache(&path, &cache) {
        with(|s| s.say(&format!("Could not save the plugin list: {e}")));
    }
    let now = sorted(&cache);
    let new = now.iter().filter(|p| !before.contains(&command_id(p))).count();
    LIST.with(|l| *l.borrow_mut() = Some(now.clone()));
    refresh_menu();

    let new_failures: Vec<&(PathBuf, String)> = report
        .failures
        .iter()
        .filter(|(m, e)| e != CANCELLED && !failed_before.contains(m))
        .collect();
    let mut msg = match now.len() {
        0 => "No plugins found".to_string(),
        1 => "1 plugin".to_string(),
        n => format!("{n} plugins"),
    };
    if !now.is_empty() {
        msg.push_str(&match new {
            0 => ", none new".to_string(),
            n => format!(", {n} new"),
        });
    }
    if !new_failures.is_empty() {
        msg.push_str(&format!(". {} could not be loaded", new_failures.len()));
    }
    if cancelled {
        msg = format!("Scan cancelled. {msg}");
    }
    with(|s| s.say(&msg));
    if !new_failures.is_empty() {
        let mut body = String::from("These plugins could not be loaded. They'll be tried again when they change, or with Rescan All Plugins.\n\n");
        for (m, e) in new_failures {
            body.push_str(&format!("{}\n{}\n{e}\n\n", short(m), m.display()));
        }
        crate::dialogs::show_text("Plugin Scan", "Plugins that could not be loaded", &body);
    }
}

/// FastEdit's own folder for a plugin's presets (formats with no preset
/// files of their own: CLAP, AU's `.feplugin`s): `<config>/Presets/
/// plugin_<format>_<id>`. VST3 presets go in the standard VST3 folders.
pub fn preset_folder(p: &PluginDesc) -> Option<PathBuf> {
    let id = fastedit_plugins::file_name_safe(&p.id).replace(' ', "_");
    let name = format!("plugin_{}_{id}", p.format.name().to_ascii_lowercase());
    crate::settings::config_dir().map(|d| d.join("Presets").join(name))
}

// ------------------------------------------------------------ saved states

/// A file name made of the plugin's format and id.
fn state_file(p: &PluginDesc) -> Option<PathBuf> {
    let id: String =
        p.id.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    let name = format!("{}_{id}.state", p.format.name().to_ascii_lowercase());
    crate::settings::config_dir().map(|d| d.join("PluginStates").join(name))
}

/// The state the plugin was last used with, if any.
pub fn last_state(p: &PluginDesc) -> Option<Vec<u8>> {
    std::fs::read(state_file(p)?).ok()
}

/// Remember the plugin's state for next time.
pub fn remember_state(p: &PluginDesc, state: &[u8]) {
    if let Some(f) = state_file(p) {
        let _ = f.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(f, state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastedit_plugins::{CacheEntry, Format};

    fn desc(name: &str, format: Format, id: &str) -> PluginDesc {
        PluginDesc {
            format,
            id: id.into(),
            name: name.into(),
            vendor: String::new(),
            version: String::new(),
            path: PathBuf::from(format!("{name}.x")),
            is_effect: true,
            features: vec![],
        }
    }

    #[test]
    fn list_is_sorted_by_name_and_each_plugin_once() {
        let entry = |plugins| CacheEntry { path: PathBuf::from("m"), modified: 0, size: 0, plugins, error: None };
        let mut cache = ScanCache::default();
        cache.entries.push(entry(vec![desc("reverb", Format::Vst3, "A"), desc("Delay", Format::Clap, "d")]));
        cache.entries.push(CacheEntry { path: PathBuf::from("n"), ..entry(vec![desc("Reverb", Format::Clap, "r"), desc("Delay", Format::Clap, "d")]) });
        let names: Vec<String> = sorted(&cache).iter().map(PluginDesc::label).collect();
        assert_eq!(names, ["Delay (CLAP)", "Reverb (CLAP)", "reverb (VST3)"]);
    }

    #[test]
    fn ids_and_labels() {
        let p = desc("Bass & Treble", Format::Vst3, "0123ABCD");
        assert_eq!(command_id(&p), "plugin:vst3:0123ABCD");
        assert_eq!(menu_text(&p), "Bass && Treble (VST3)");
        let f = state_file(&desc("x", Format::Clap, "com.vendor/odd id")).unwrap();
        assert_eq!(f.file_name().unwrap(), "clap_com.vendor_odd_id.state");
    }
}
