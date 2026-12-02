//! Your own effect presets, and the settings each effect was last used with.
//!
//! A preset is a small text file you can send to someone else:
//!
//! ```text
//! # FastEdit effect preset
//! effect = echo
//! name = Slapback
//! delay = 120
//! feedback = -20
//! ```
//!
//! Values are keyed by the effect's parameter ids, so a preset still loads
//! after an effect gains settings (they take their defaults). Saved presets
//! live in `<FastEdit folder>/Presets/<effect id>/`; any preset file found
//! anywhere under `Presets` is offered to the effect it names.
//!
//! The last-used settings go to `<FastEdit folder>/effects.ini`, one
//! `effect.param = value` line each.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use fastedit_dsp::Effect;

/// Preset file extension.
pub const EXT: &str = "fepreset";

/// One of your presets.
#[derive(Debug, Clone, PartialEq)]
pub struct UserPreset {
    pub name: String,
    /// One per parameter, in `params()` order.
    pub values: Vec<f32>,
    pub path: PathBuf,
}

/// The preset file text for `values` of `effect`.
pub fn to_text(effect: &dyn Effect, name: &str, values: &[f32]) -> String {
    let mut out = format!("# FastEdit effect preset\neffect = {}\nname = {}\n", effect.id(), one_line(name));
    for (p, v) in effect.params().iter().zip(values) {
        out.push_str(&format!("{} = {}\n", p.id, v));
    }
    out
}

/// Read a preset file's text for `effect`: its name and values (missing
/// ones at their defaults, all clamped). None if it's for another effect or
/// isn't a preset.
pub fn parse(text: &str, effect: &dyn Effect) -> Option<(String, Vec<f32>)> {
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            fields.insert(k.trim(), v.trim());
        }
    }
    if fields.get("effect") != Some(&effect.id()) {
        return None;
    }
    let name = fields.get("name").map(|s| s.to_string()).filter(|s| !s.is_empty())?;
    let values = effect
        .params()
        .iter()
        .map(|p| p.clamp(fields.get(p.id).and_then(|v| v.parse::<f32>().ok()).unwrap_or(p.default)))
        .collect();
    Some((name, values))
}

fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

/// A file name for a preset called `name` (characters Windows, macOS and
/// Linux don't allow become `_`).
pub fn file_stem(name: &str) -> String {
    let s: String = one_line(name)
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    let s = s.trim_matches(|c: char| c == '.' || c.is_whitespace()).to_string();
    if s.is_empty() { "Preset".into() } else { s }
}

/// `<FastEdit folder>/Presets`.
pub fn root() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join("Presets"))
}

/// Every preset under `root` for `effect`, sorted by name.
pub fn list_in(root: &Path, effect: &dyn Effect) -> Vec<UserPreset> {
    let mut files = Vec::new();
    collect(root, 0, &mut files);
    let mut out: Vec<UserPreset> = files
        .into_iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            let (name, values) = parse(&text, effect)?;
            Some(UserPreset { name, values, path })
        })
        .collect();
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

/// Preset files in `dir` and one level of folders below it.
fn collect(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            if depth == 0 {
                collect(&path, 1, out);
            }
        } else if path.extension().is_some_and(|x| x.eq_ignore_ascii_case(EXT)) {
            out.push(path);
        }
    }
}

pub fn list(effect: &dyn Effect) -> Vec<UserPreset> {
    root().map(|r| list_in(&r, effect)).unwrap_or_default()
}

/// Save a preset under `root` (replacing one of the same name).
pub fn save_in(root: &Path, effect: &dyn Effect, name: &str, values: &[f32]) -> std::io::Result<PathBuf> {
    let dir = root.join(effect.id());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.{EXT}", file_stem(name)));
    std::fs::write(&path, to_text(effect, name, values))?;
    Ok(path)
}

pub fn save(effect: &dyn Effect, name: &str, values: &[f32]) -> std::io::Result<PathBuf> {
    let root = root().ok_or_else(|| std::io::Error::other("no settings folder"))?;
    save_in(&root, effect, name, values)
}

// ----------------------------------------------------- last-used settings

/// `effects.ini` text from last-used values (`effect id` → values).
pub fn last_to_text(last: &HashMap<String, Vec<f32>>) -> String {
    let mut ids: Vec<&String> = last.keys().collect();
    ids.sort();
    let mut out = String::from("# FastEdit: the settings each effect was last used with\n");
    for id in ids {
        let Some(effect) = find(id) else { continue };
        for (p, v) in effect.params().iter().zip(&last[id]) {
            out.push_str(&format!("{id}.{} = {v}\n", p.id));
        }
    }
    out
}

/// Last-used values from `effects.ini` text, per effect (missing params at
/// their defaults, all clamped).
pub fn last_from_text(text: &str) -> HashMap<String, Vec<f32>> {
    let mut raw: HashMap<&str, HashMap<&str, f32>> = HashMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.trim().split_once('=') else { continue };
        let Some((effect, param)) = k.trim().split_once('.') else { continue };
        let Ok(v) = v.trim().parse::<f32>() else { continue };
        raw.entry(effect).or_default().insert(param, v);
    }
    raw.into_iter()
        .filter_map(|(id, vals)| {
            let effect = find(id)?;
            let values = effect
                .params()
                .iter()
                .map(|p| p.clamp(vals.get(p.id).copied().unwrap_or(p.default)))
                .collect();
            Some((id.to_string(), values))
        })
        .collect()
}

/// Effects and generators by id.
fn find(id: &str) -> Option<&'static dyn Effect> {
    fastedit_dsp::registry().iter().chain(fastedit_dsp::generators()).find(|e| e.id() == id).copied()
}

fn last_path() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join("effects.ini"))
}

pub fn load_last() -> HashMap<String, Vec<f32>> {
    last_path().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| last_from_text(&t)).unwrap_or_default()
}

pub fn save_last(last: &HashMap<String, Vec<f32>>) {
    if let Some(p) = last_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, last_to_text(last));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo() -> &'static dyn Effect {
        find("echo").expect("echo effect")
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fastedit-presets-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn preset_text_round_trips_and_names_its_effect() {
        let e = echo();
        let mut values = e.defaults();
        values[0] = e.params()[0].clamp(values[0] + 1.0);
        let text = to_text(e, "My slapback", &values);
        let (name, back) = parse(&text, e).unwrap();
        assert_eq!(name, "My slapback");
        assert_eq!(back, values);
        // Not for another effect.
        assert!(parse(&text, find("reverse").unwrap()).is_none());
        assert!(parse("hello", e).is_none());
    }

    #[test]
    fn missing_or_wild_values_load_sensibly() {
        let e = echo();
        let first = e.params()[0];
        let text = format!("effect = echo\nname = Partial\n{} = 1e30\nnot_a_param = 5\n", first.id);
        let (_, v) = parse(&text, e).unwrap();
        assert_eq!(v.len(), e.params().len());
        assert_eq!(v[0], first.limit_max, "clamped to the hard limit");
        assert_eq!(v[1..], e.defaults()[1..], "the rest are defaults");
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_stem("Car: fast/slow?"), "Car_ fast_slow_");
        assert_eq!(file_stem("  ..  "), "Preset");
        assert_eq!(file_stem("a\nb"), "a b");
    }

    #[test]
    fn save_list_and_replace_in_a_folder() {
        let root = temp_dir("save");
        let e = echo();
        let d = e.defaults();
        save_in(&root, e, "Zeta", &d).unwrap();
        let p = save_in(&root, e, "alpha", &d).unwrap();
        assert!(p.starts_with(root.join("echo")));
        // A file someone sent, dropped straight into Presets.
        std::fs::write(root.join("shared.fepreset"), to_text(e, "Shared", &d)).unwrap();
        // Another effect's preset isn't listed.
        save_in(&root, find("reverse").unwrap(), "Other", &[]).unwrap();
        let names: Vec<String> = list_in(&root, e).into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["alpha", "Shared", "Zeta"]);
        // Saving the same name again replaces it.
        save_in(&root, e, "alpha", &d).unwrap();
        assert_eq!(list_in(&root, e).len(), 3);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn last_used_settings_round_trip() {
        let e = echo();
        let mut v = e.defaults();
        v[0] = e.params()[0].clamp(v[0] + 2.0);
        let mut last = HashMap::new();
        last.insert("echo".to_string(), v.clone());
        last.insert("no_such_effect".to_string(), vec![1.0]);
        let back = last_from_text(&last_to_text(&last));
        assert_eq!(back.get("echo"), Some(&v));
        assert!(!back.contains_key("no_such_effect"));
    }
}
