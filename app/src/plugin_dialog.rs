//! Plugin effects (VST3, CLAP): FastEdit's parameter list (a Parameters
//! list, a slider for the selected one and an edit box for typed values)
//! or the plugin's own window, live preview (F4 / F8), then rendered over
//! the selection offline.
//!
//! The `Plugin` lives here on the UI thread. Preview hands the engine its
//! realtime processor; on OK that comes back through the engine's garbage
//! queue (`finish_preview`) before an offline processor renders on a
//! `progress::run` worker. See `fastedit_plugins` for the threading rules.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use fastedit_core::Audio;
use fastedit_plugins::{Error, ParamInfo, ParentWindow, Plugin, PluginDesc, Preset, PresetKind, ProcessMode};
use wxdragon::prelude::*;

use crate::dialogs::Form;
use crate::settings::PluginView;
use crate::state::with;

/// The largest block a plugin is asked for (longer buffers are split).
const MAX_BLOCK: usize = 1024;
/// The longest tail rendered after the selection; an endless one stops here.
const MAX_TAIL_SECS: f64 = 30.0;
/// Slider positions for a continuous parameter.
const SLIDER_STEPS: i32 = 100;
/// The most slider positions a stepped parameter gets.
const MAX_SLIDER_STEPS: u32 = 10_000;

/// Effects > Plugins > a plugin.
pub fn run(desc: PluginDesc) {
    run_with(desc, None);
}

/// The plugin's dialog, starting from `state` if given (Reopen Last
/// Effect), otherwise from the state it was last used with (if Settings
/// say effects remember their settings).
pub fn run_with(desc: PluginDesc, state: Option<Vec<u8>>) {
    let Some((frame, audio, range, view)) = target() else { return };
    let Some(mut plugin) = load(&desc, &audio) else { return };
    let remembered = with(|s| s.settings.remember_effect_settings).unwrap_or(true);
    if let Some(st) = state.or_else(|| remembered.then(|| crate::plugins::last_state(&desc)).flatten()) {
        let _ = plugin.load_state(&st);
    }
    let plugin = Rc::new(RefCell::new(plugin));
    let ok = show(frame, &plugin, &desc, range.clone(), view);
    finish_preview(&plugin);
    if !ok {
        with(|s| s.say("Cancelled"));
        return;
    }
    let state = plugin.borrow_mut().save_state().ok();
    if let Some(st) = &state {
        crate::plugins::remember_state(&desc, st);
    }
    apply(&plugin, &desc, state, &audio, range);
}

/// Repeat Last Effect for a plugin: the same state, no dialog.
pub fn repeat(desc: PluginDesc, state: Option<Vec<u8>>) {
    let Some((_, audio, range, _)) = target() else { return };
    let Some(mut plugin) = load(&desc, &audio) else { return };
    if let Some(st) = &state {
        let _ = plugin.load_state(st);
    }
    apply(&Rc::new(RefCell::new(plugin)), &desc, state, &audio, range);
}

/// The sound and the part an effect works on (stopping playback first).
fn target() -> Option<(Frame, Audio, Range<usize>, PluginView)> {
    let (frame, audio, range, view) = with(|s| {
        if !s.need_doc() {
            return None;
        }
        s.stop_for_edit();
        let d = s.doc.as_ref().unwrap();
        Some((s.frame, d.audio().clone(), d.target_range(), s.settings.plugin_view))
    })??;
    if range.is_empty() {
        with(|s| s.say("Nothing to process"));
        return None;
    }
    Some((frame, audio, range, view))
}

fn load(desc: &PluginDesc, audio: &Audio) -> Option<Plugin> {
    let r = {
        let _busy = BusyCursor::new(None);
        Plugin::load(desc, audio.rate() as f64, MAX_BLOCK, audio.channels())
    };
    match r {
        Ok(p) => Some(p),
        Err(e) => {
            with(|s| s.say(&format!("{} could not be loaded. {e}", desc.name)));
            None
        }
    }
}

/// Stop the preview and wait (briefly) for the engine to hand the
/// plugin's realtime processor back.
fn finish_preview(plugin: &Rc<RefCell<Plugin>>) {
    with(|s| {
        if let Some(en) = s.engine.as_mut() {
            en.stop();
            en.set_processor(None);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while plugin.borrow().processor_in_use() && Instant::now() < deadline {
        with(|s| {
            if let Some(en) = s.engine.as_mut() {
                en.poll();
            }
        });
        plugin.borrow_mut().poll();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Render the plugin over `range` and put the result in the sound.
fn apply(plugin: &Rc<RefCell<Plugin>>, desc: &PluginDesc, state: Option<Vec<u8>>, audio: &Audio, range: Range<usize>) {
    // If the preview processor never came back (a stalled device), a fresh
    // copy of the plugin with the same settings does the work. Declared
    // first so it outlives its processor.
    let mut fresh: Option<Plugin> = None;
    let first = plugin.borrow_mut().processor(ProcessMode::Offline);
    let proc = match first {
        Ok(p) => p,
        Err(Error::InUse) => {
            let Some(mut p) = load(desc, audio) else { return };
            if let Some(st) = &state {
                let _ = p.load_state(st);
            }
            match fresh.insert(p).processor(ProcessMode::Offline) {
                Ok(p) => p,
                Err(e) => {
                    with(|s| s.say(&format!("{} could not start. {e}", desc.name)));
                    return;
                }
            }
        }
        Err(e) => {
            with(|s| s.say(&format!("{} could not start. {e}", desc.name)));
            return;
        }
    };
    crate::effect_dialog::set_last_plugin(desc.clone(), state);
    let tail = proc.tail().frames_or((MAX_TAIL_SECS * audio.rate() as f64) as usize);
    let name = desc.name.clone();
    let (result, proc) = {
        let audio = audio.clone();
        crate::progress::run(&format!("Applying {name}"), move |p| {
            let mut proc = proc;
            let r = fastedit_dsp::apply_processor(&mut proc, &audio, range, tail, p);
            (r, proc)
        })
    };
    drop(proc);
    drop(fresh);
    let Ok(rendered) = result else {
        with(|s| s.say(&format!("{name} cancelled; nothing was changed")));
        return;
    };
    with(|s| {
        let d = s.doc.as_mut().unwrap();
        d.replace_range(&name, rendered.replace, &rendered.audio);
        s.edited(&format!("{name} applied"));
    });
}

// ------------------------------------------------------------------ helpers

/// The Presets entry for "the settings as they are".
const CUSTOM: &str = "Custom";

/// Each preset's text in the list, every one different (the sorted list
/// finds entries by text): its name; where names clash, with its category
/// or what it is ("built in", "file") added, and a number if still needed.
fn preset_labels(presets: &[Preset]) -> Vec<String> {
    let count = |labels: &[String], l: &str| labels.iter().filter(|x| x.eq_ignore_ascii_case(l)).count();
    let names: Vec<String> = presets.iter().map(|p| p.name.trim().to_string()).collect();
    let mut labels: Vec<String> = presets
        .iter()
        .zip(&names)
        .map(|(p, n)| {
            let clash = count(&names, n) > 1;
            let n = if n.is_empty() || n.eq_ignore_ascii_case(CUSTOM) { format!("{n} preset").trim().to_string() } else { n.clone() };
            if clash {
                let what = match (&p.kind, p.category.trim()) {
                    (_, c) if !c.is_empty() => c.to_string(),
                    (PresetKind::Builtin(_), _) => "built in".to_string(),
                    (PresetKind::File(_), _) => "file".to_string(),
                };
                format!("{n} ({what})")
            } else {
                n
            }
        })
        .collect();
    for i in 0..labels.len() {
        let mut k = 2;
        while labels[..i].iter().any(|x| x.eq_ignore_ascii_case(&labels[i])) {
            labels[i] = format!("{} ({k})", labels[i].trim_end_matches(&format!(" ({})", k - 1)));
            k += 1;
        }
    }
    labels
}

/// The Presets list: Custom, then every preset under its label.
fn preset_entries(presets: Vec<Preset>) -> Vec<(String, Option<Preset>)> {
    let labels = preset_labels(&presets);
    std::iter::once((CUSTOM.to_string(), None)).chain(labels.into_iter().zip(presets.into_iter().map(Some))).collect()
}

/// Select the item reading 	ext in a sorted list.
fn select_text(list: ListBox, text: &str) {
    if let Some(i) = (0..list.get_count()).find(|&i| list.get_string(i).as_deref() == Some(text)) {
        list.set_selection(i, true);
    }
}

/// The parameters the list shows: not hidden, not read-only meters, not
/// the plugin's own bypass.
fn shown(params: &[ParamInfo]) -> Vec<ParamInfo> {
    params.iter().filter(|p| !p.hidden && !p.read_only && !p.bypass).cloned().collect()
}

/// The plugin's text for a value, with the unit added if the text lacks it.
fn with_unit(text: &str, unit: &str) -> String {
    let text = text.trim();
    let unit = unit.trim();
    if unit.is_empty() || text.to_lowercase().ends_with(&unit.to_lowercase()) {
        text.to_string()
    } else {
        format!("{text} {unit}")
    }
}

/// A Parameters list row: "Cutoff: 1200 Hz".
fn row_text(name: &str, value: &str) -> String {
    format!("{}: {value}", name.trim())
}

fn slider_max(p: &ParamInfo) -> i32 {
    if p.steps > 0 { p.steps.min(MAX_SLIDER_STEPS) as i32 } else { SLIDER_STEPS }
}

fn slider_pos(p: &ParamInfo, v: f64) -> i32 {
    let max = slider_max(p);
    if p.max == p.min {
        return 0;
    }
    (((v - p.min) / (p.max - p.min)) * max as f64).round().clamp(0.0, max as f64) as i32
}

/// The value at slider position `pos` (stepped parameters land on a step).
fn slider_value(p: &ParamInfo, pos: i32) -> f64 {
    let max = slider_max(p);
    let frac = (pos.clamp(0, max) as f64) / max as f64;
    if p.steps > 0 {
        p.step_value((frac * p.steps as f64).round() as u32)
    } else {
        p.min + (p.max - p.min) * frac
    }
}

/// The first number in `s` ("-6.5 dB" → -6.5; "1,5" → 1.5).
fn leading_number(s: &str) -> Option<f64> {
    let s = s.trim().replace(',', ".");
    let start = s.find(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.')?;
    let rest = &s[start..];
    let end = rest
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || (i == 0 && (c == '-' || c == '+'))))
        .map_or(rest.len(), |(i, _)| i);
    rest[..end].parse().ok()
}

/// The value in `lo..=hi` whose shown number (`show`) is closest to
/// `target`, assuming the shown number rises or falls steadily across the
/// range. For typed numbers a plugin can't parse itself (VST3 values are
/// 0–1 underneath, a gain may be linear underneath its dB text). None if
/// the text has no numbers to go by.
fn find_value(lo: f64, hi: f64, target: f64, mut show: impl FnMut(f64) -> Option<f64>) -> Option<f64> {
    // Ends that show no number ("-inf dB", "Off"): step in a little.
    let end = |from: f64, to: f64, show: &mut dyn FnMut(f64) -> Option<f64>| {
        (0..4).map(|k| from + (to - from) * [0.0, 1e-4, 1e-2, 0.05][k]).find_map(|x| show(x).map(|v| (x, v)))
    };
    let (l, a) = end(lo, hi, &mut show)?;
    let (h, b) = end(hi, lo, &mut show)?;
    if a == b {
        return None;
    }
    let rising = b > a;
    if (rising && target <= a) || (!rising && target >= a) {
        return Some(l);
    }
    if (rising && target >= b) || (!rising && target <= b) {
        return Some(h);
    }
    let (mut l, mut h) = (l, h);
    for _ in 0..48 {
        let m = (l + h) / 2.0;
        match show(m) {
            Some(v) if (v < target) == rising => l = m,
            Some(_) => h = m,
            None => break,
        }
    }
    // Whichever side shows the closer number.
    let dist = |x: f64, show: &mut dyn FnMut(f64) -> Option<f64>| show(x).map_or(f64::INFINITY, |v| (v - target).abs());
    Some(if dist(l, &mut show) <= dist(h, &mut show) { l } else { h })
}

/// What a typed value means for parameter `p`: a number (the plugin's own
/// parsing or a search of its text, whichever reads closer), else the
/// plugin's parsing, else a choice by name.
fn typed_value(plugin: &mut Plugin, p: &ParamInfo, text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let parsed = plugin.text_to_value(p.id, text);
    let id = p.id;
    // A typed number: the plugin's own parsing isn't always right (some
    // return an end of the range for "-17.9 dB"), so it's checked against
    // a search of the plugin's text, and whichever shows the closer number
    // wins.
    if let Some(target) = leading_number(text) {
        let found = find_value(p.min, p.max, target, |v| leading_number(&plugin.value_text(id, v)));
        let mut shows = |v: f64| leading_number(&plugin.value_text(id, v)).map(|n| (n - target).abs());
        let best = match (parsed, found) {
            (Some(a), Some(b)) => {
                let (da, db) = (shows(a).unwrap_or(f64::INFINITY), shows(b).unwrap_or(f64::INFINITY));
                Some(if da <= db { a } else { b })
            }
            (a, b) => a.or(b),
        };
        if best.is_some() {
            return best;
        }
    } else if let Some(v) = parsed {
        return Some(v);
    }
    if p.steps > 0 && p.steps <= 1000 {
        let options: Vec<(f64, String)> =
            (0..=p.steps).map(|k| p.step_value(k)).map(|v| (v, plugin.value_text(p.id, v).to_lowercase())).collect();
        let t = text.to_lowercase();
        if let Some((v, _)) = options.iter().find(|(_, s)| *s == t).or_else(|| options.iter().find(|(_, s)| s.starts_with(&t))) {
            return Some(*v);
        }
    }
    None
}

/// The plugin's own window can be shown here.
fn editor_possible() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

fn parent_window(handle: *mut std::ffi::c_void) -> Option<ParentWindow> {
    if handle.is_null() {
        None
    } else if cfg!(windows) {
        Some(ParentWindow::Win32(handle))
    } else if cfg!(target_os = "macos") {
        Some(ParentWindow::Cocoa(handle))
    } else {
        None
    }
}

/// How the plugin's window was closed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EditorEnd {
    /// Back to the parameter list.
    Back,
    Apply,
    Cancel,
}

const EDITOR_CANCEL: i32 = 2;

/// An open plugin window: its dialog and the panel the editor sits in.
type OpenEditor = Rc<RefCell<Option<(Dialog, Panel)>>>;

/// Show the plugin's own window (modal) until it's closed.
fn show_editor(
    parent: &Dialog,
    plugin: &Rc<RefCell<Plugin>>,
    name: &str,
    open: &OpenEditor,
    preview: Rc<dyn Fn()>,
    stop: Rc<dyn Fn()>,
) -> EditorEnd {
    let dlg = Dialog::builder(parent, &format!("{name} (plugin window)")).with_style(DialogStyle::DefaultDialogStyle).build();
    let host = Panel::builder(&dlg).with_size(Size::new(400, 300)).build();
    let back = Button::builder(&dlg).with_id(ID_CANCEL).with_label("&Back to Parameter List").build();
    let preview_btn = Button::builder(&dlg).with_label("&Preview (F4)").build();
    let stop_btn = Button::builder(&dlg).with_label("S&top (F8)").build();
    let apply_btn = Button::builder(&dlg).with_id(ID_OK).with_label("&Apply").build();
    let cancel = Button::builder(&dlg).with_label("&Cancel Effect").build();
    let size = match parent_window(host.get_handle()) {
        Some(pw) => plugin.borrow_mut().open_editor(pw),
        None => Err(Error::NotSupported("The plugin's own window isn't available on this system yet.".into())),
    };
    let (w, h) = match size {
        Ok(s) => s,
        Err(e) => {
            dlg.destroy();
            with(|s| s.say(&e.to_string()));
            return EditorEnd::Back;
        }
    };
    host.set_min_size(Size::new(w as i32, h as i32));
    let root = BoxSizer::builder(Orientation::Vertical).build();
    root.add(&host, 1, SizerFlag::Expand, 0);
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    for b in [back, preview_btn, stop_btn] {
        row.add(&b, 0, SizerFlag::All, 4);
    }
    row.add_stretch_spacer(1);
    for b in [apply_btn, cancel] {
        row.add(&b, 0, SizerFlag::All, 4);
    }
    root.add_sizer(&row, 0, SizerFlag::Expand, 0);
    dlg.set_sizer_and_fit(root, true);
    dlg.centre();
    {
        let p = preview.clone();
        preview_btn.on_click(move |_| p());
    }
    {
        let s = stop.clone();
        stop_btn.on_click(move |_| s());
    }
    cancel.on_click(move |_| dlg.end_modal(EDITOR_CANCEL));
    dlg.on_char_hook(move |e: WindowEventData| {
        let mut handled = false;
        if let WindowEventData::Keyboard(k) = &e
            && !k.control_down()
            && !k.alt_down()
        {
            match k.get_key_code().unwrap_or(0) {
                WXK_F4 => {
                    preview();
                    handled = true;
                }
                WXK_F8 => {
                    stop();
                    handled = true;
                }
                _ => {}
            }
        }
        e.skip(!handled);
    });
    *open.borrow_mut() = Some((dlg, host));
    let r = dlg.show_modal();
    *open.borrow_mut() = None;
    plugin.borrow_mut().close_editor();
    dlg.destroy();
    match r {
        ID_OK => EditorEnd::Apply,
        EDITOR_CANCEL => EditorEnd::Cancel,
        _ => EditorEnd::Back,
    }
}

// ------------------------------------------------------------------- dialog

fn show(
    frame: Frame,
    plugin: &Rc<RefCell<Plugin>>,
    desc: &PluginDesc,
    range: Range<usize>,
    view: PluginView,
) -> bool {
    let form = Form::new(&frame, &desc.label());
    let params: Rc<RefCell<Vec<ParamInfo>>> = Rc::new(RefCell::new(shown(plugin.borrow().params())));
    // Presets: the plugin's own programs and presets, preset files for it
    // (VST3's standard folders), and yours. A sorted list (type to jump)
    // with Add / Remove after it; after the parameters unless Settings put
    // presets first. Entries are found by their (unique) text.
    let presets_first = with(|s| s.settings.presets_first).unwrap_or(false);
    let app_folder = crate::plugins::preset_folder(desc);
    let extra_dirs: Vec<PathBuf> = app_folder.iter().cloned().collect();
    // (A big preset library can take a few seconds to list.)
    let found = {
        let _busy = BusyCursor::new(None);
        plugin.borrow_mut().presets(&extra_dirs)
    };
    let entries: Rc<RefCell<Vec<(String, Option<Preset>)>>> = Rc::new(RefCell::new(preset_entries(found)));
    let make_presets = || {
        let e = entries.borrow();
        let names: Vec<&str> = e.iter().map(|(n, _)| n.as_str()).collect();
        let list = form.sorted_list("Presets", &names);
        select_text(list, CUSTOM);
        let add = Button::builder(&form.dlg).with_label("A&dd Preset...").build();
        let remove = Button::builder(&form.dlg).with_label("Remo&ve Preset").build();
        form.button_row(&[add, remove]);
        (list, add, remove)
    };
    let early = presets_first.then(make_presets);
    let list = form.list("Parameters", &[]);
    let slider = form.slider("Value", 0, SLIDER_STEPS, 0);
    let slider_label = form.last_label();
    let edit = form.text_enter("Type a value and press Enter", "");
    let (preset_list, add_btn, remove_btn) = early.unwrap_or_else(make_presets);
    let has_editor = editor_possible() && plugin.borrow_mut().has_editor();
    let window_btn = has_editor.then(|| Button::builder(&form.dlg).with_label("Plugin &Window...").build());
    let preview_btn = Button::builder(&form.dlg).with_label("&Preview (F4)").build();
    let stop_btn = Button::builder(&form.dlg).with_label("S&top (F8)").build();
    let reset_btn = Button::builder(&form.dlg).with_label("&Reset").build();
    let mut extra = Vec::new();
    extra.extend(window_btn);
    extra.extend([preview_btn, stop_btn, reset_btn]);
    form.finish_layout(&extra);

    let current: Rc<Cell<usize>> = Rc::new(Cell::new(0));
    // A parameter's value as the plugin says it.
    let text_of = {
        let plugin = plugin.clone();
        move |p: &ParamInfo| {
            let mut pl = plugin.borrow_mut();
            let v = pl.value(p.id);
            with_unit(&pl.value_text(p.id, v), &p.unit)
        }
    };
    // Point the slider and edit box at the selected parameter.
    let sync = {
        let (params, current, plugin, text_of) = (params.clone(), current.clone(), plugin.clone(), text_of.clone());
        move |edit_too: bool| {
            let ps = params.borrow();
            let Some(p) = ps.get(current.get()) else {
                slider.enable(false);
                edit.enable(false);
                return;
            };
            let v = plugin.borrow_mut().value(p.id);
            let max = slider_max(p);
            if slider.max() != max {
                slider.set_range(0, max);
            }
            let pos = slider_pos(p, v);
            if slider.value() != pos {
                slider.set_value(pos);
            }
            let text = text_of(p);
            slider.set_accessibility_label(&p.name);
            slider.set_accessibility_value(&text);
            if let Some(l) = &slider_label {
                l.set_label(&format!("{}:", p.name));
            }
            edit.set_accessibility_label(&format!("Type a value for {} and press Enter", p.name));
            if edit_too && !edit.has_focus() {
                edit.set_value(&text);
            }
        }
    };
    // Fill (or refresh) the Parameters list.
    let fill = {
        let (params, current, text_of) = (params.clone(), current.clone(), text_of.clone());
        move || {
            let rows: Vec<String> = params.borrow().iter().map(|p| row_text(&p.name, &text_of(p))).collect();
            if list.get_count() as usize != rows.len() {
                let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
                list.set_items(&refs);
                if !rows.is_empty() {
                    current.set(current.get().min(rows.len() - 1));
                    list.set_selection(current.get() as u32, true);
                }
            } else {
                for (i, t) in rows.iter().enumerate() {
                    if list.get_string(i as u32).as_deref() != Some(t.as_str()) {
                        list.set_string(i as u32, t);
                    }
                }
            }
        }
    };
    // One parameter's row.
    let refresh_row = {
        let (params, text_of) = (params.clone(), text_of.clone());
        move |i: usize| {
            if let Some(p) = params.borrow().get(i) {
                let t = row_text(&p.name, &text_of(p));
                if list.get_string(i as u32).as_deref() != Some(t.as_str()) {
                    list.set_string(i as u32, &t);
                }
            }
        }
    };
    fill();
    sync(true);
    if params.borrow().is_empty() {
        list.set_items(&["This plugin has no settings of its own; use its window or apply it as it is"]);
    }

    // Changes the plugin reports right after a preset loads are the
    // preset's own, not edits: ignored for this many timer ticks.
    let quiet_ticks = Rc::new(Cell::new(0u32));
    // A setting changed by hand: the list shows Custom.
    let mark_custom = move || {
        if preset_list.get_string_selection().as_deref() != Some(CUSTOM) {
            select_text(preset_list, CUSTOM);
        }
    };
    {
        let (entries, plugin, fill, sync, quiet) = (entries.clone(), plugin.clone(), fill.clone(), sync.clone(), quiet_ticks.clone());
        preset_list.on_selection_changed(move |_| {
            let Some(text) = preset_list.get_string_selection() else { return };
            let Some(Some(p)) = entries.borrow().iter().find(|(n, _)| *n == text).map(|e| e.1.clone()) else { return };
            let r = plugin.borrow_mut().load_preset(&p);
            match r {
                Ok(()) => {
                    quiet.set(10);
                    fill();
                    sync(true);
                }
                Err(e) => {
                    with(|s| s.say(&e.to_string()));
                }
            }
        });
    }
    // Refill the list after adding or removing one, selecting `pick`.
    let refill = {
        let (entries, plugin, extra_dirs) = (entries.clone(), plugin.clone(), extra_dirs.clone());
        move |pick: &dyn Fn(&Option<Preset>) -> bool| {
            let fresh = preset_entries(plugin.borrow_mut().presets(&extra_dirs));
            let names: Vec<&str> = fresh.iter().map(|(n, _)| n.as_str()).collect();
            preset_list.set_items(&names);
            let chosen = fresh.iter().find(|(_, p)| pick(p)).map_or(CUSTOM, |(n, _)| n.as_str());
            select_text(preset_list, chosen);
            drop(names);
            *entries.borrow_mut() = fresh;
        }
    };
    {
        let (plugin, refill, app_folder, quiet) = (plugin.clone(), refill.clone(), app_folder.clone(), quiet_ticks.clone());
        let dlg = form.dlg;
        add_btn.on_click(move |_| {
            let Some(name) = crate::effect_dialog::ask_preset_name(&dlg) else { return };
            let dir = plugin.borrow().user_preset_folder().or_else(|| app_folder.clone());
            let Some(dir) = dir else {
                with(|s| s.say("There's no folder to keep presets in"));
                return;
            };
            let ext = plugin.borrow().preset_extension();
            let target = dir.join(format!("{}.{ext}", fastedit_plugins::file_name_safe(&name)));
            if target.exists() {
                let msg = format!("You already have a preset called {name}. Replace it?");
                let r = MessageDialog::builder(&dlg, &msg, "Add Preset")
                    .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion)
                    .build()
                    .show_modal();
                if r != ID_YES {
                    preset_list.set_focus();
                    return;
                }
            }
            let r = plugin.borrow_mut().save_preset(Some(&dir), &name);
            match r {
                Ok(path) => {
                    quiet.set(10);
                    refill(&|p| matches!(p, Some(Preset { kind: PresetKind::File(f), .. }) if *f == path));
                    with(|s| s.say(&format!("Preset {name} saved")));
                }
                Err(e) => {
                    with(|s| s.say(&format!("Could not save the preset. {e}")));
                }
            }
            preset_list.set_focus();
        });
    }
    {
        let (entries, plugin, refill, app_folder) = (entries.clone(), plugin.clone(), refill.clone(), app_folder.clone());
        let dlg = form.dlg;
        remove_btn.on_click(move |_| {
            let text = preset_list.get_string_selection().unwrap_or_default();
            let entry = entries.borrow().iter().find(|(n, _)| *n == text).and_then(|e| e.1.clone());
            let yours: Vec<PathBuf> = plugin.borrow().user_preset_folder().into_iter().chain(app_folder.clone()).collect();
            let path = match entry.map(|p| p.kind) {
                Some(PresetKind::File(f)) if yours.iter().any(|d| f.starts_with(d)) => f,
                Some(PresetKind::File(_)) => {
                    with(|s| s.say("Only presets you saved can be removed here"));
                    return;
                }
                Some(PresetKind::Builtin(_)) => {
                    with(|s| s.say("The plugin's own presets can't be removed; choose one of yours"));
                    return;
                }
                None => {
                    with(|s| s.say("Choose one of your presets in the Presets list first"));
                    return;
                }
            };
            let msg = format!("Remove the preset {text}?");
            let r = MessageDialog::builder(&dlg, &msg, "Remove Preset")
                .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion)
                .build()
                .show_modal();
            if r == ID_YES {
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        refill(&|p| p.is_none());
                        with(|s| s.say(&format!("Preset {text} removed")));
                    }
                    Err(e) => {
                        with(|s| s.say(&format!("Could not remove the preset: {e}")));
                    }
                }
            }
            preset_list.set_focus();
        });
    }

    {
        let (current, sync) = (current.clone(), sync.clone());
        list.on_selection_changed(move |_| {
            if let Some(row) = list.get_selection() {
                current.set(row as usize);
            }
            sync(true);
        });
    }
    // The slider sets the parameter; its accessible value becomes the
    // plugin's text, set while the slider still handles the key, so the
    // screen reader reads that one value (FastRoute's way).
    {
        let (params, current, plugin, text_of, refresh_row) =
            (params.clone(), current.clone(), plugin.clone(), text_of.clone(), refresh_row.clone());
        slider.on_slider(move |_| {
            let i = current.get();
            let Some(p) = params.borrow().get(i).cloned() else { return };
            plugin.borrow_mut().set_value(p.id, slider_value(&p, slider.value()));
            mark_custom();
            let text = text_of(&p);
            slider.set_accessibility_value(&text);
            if !edit.has_focus() {
                edit.set_value(&text);
            }
            refresh_row(i);
        });
    }
    // Left and Right in the list move the selected parameter a slider step.
    {
        let (params, current, plugin, text_of, refresh_row, sync) =
            (params.clone(), current.clone(), plugin.clone(), text_of.clone(), refresh_row.clone(), sync.clone());
        list.on_key_down(move |e: WindowEventData| {
            let WindowEventData::Keyboard(k) = &e else {
                e.skip(true);
                return;
            };
            let dir = match k.get_key_code().unwrap_or(0) {
                WXK_LEFT => -1,
                WXK_RIGHT => 1,
                _ => 0,
            };
            if dir == 0 || k.control_down() || k.alt_down() || k.shift_down() {
                e.skip(true);
                return;
            }
            let i = current.get();
            if let Some(p) = params.borrow().get(i).cloned() {
                let v = plugin.borrow_mut().value(p.id);
                let pos = (slider_pos(&p, v) + dir).clamp(0, slider_max(&p));
                plugin.borrow_mut().set_value(p.id, slider_value(&p, pos));
                mark_custom();
                refresh_row(i);
                sync(true);
                let said = text_of(&p);
                with(|s| s.say(&said));
            }
            e.skip(false);
        });
    }
    // A typed value: Enter, or leaving the box.
    let take_typed = {
        let (params, current, plugin, text_of, refresh_row, sync) =
            (params.clone(), current.clone(), plugin.clone(), text_of.clone(), refresh_row.clone(), sync.clone());
        move |speak: bool| {
            let i = current.get();
            let Some(p) = params.borrow().get(i).cloned() else { return };
            let typed = edit.get_value();
            if typed.trim() == text_of(&p) {
                return;
            }
            let v = typed_value(&mut plugin.borrow_mut(), &p, &typed);
            match v {
                Some(v) => {
                    plugin.borrow_mut().set_value(p.id, v);
                    mark_custom();
                    refresh_row(i);
                    let said = text_of(&p);
                    edit.set_value(&said);
                    sync(false);
                    if speak {
                        with(|s| s.say(&said));
                    }
                }
                None => {
                    if speak {
                        with(|s| s.say(&format!("{} doesn't understand {}", p.name, typed.trim())));
                    }
                }
            }
        }
    };
    {
        let take = take_typed.clone();
        edit.on_text_enter(move |_| take(true));
    }
    {
        let take = take_typed.clone();
        edit.on_kill_focus(move |e: WindowEventData| {
            take(false);
            e.skip(true);
        });
    }

    // Preview: the engine plays the selection through the plugin's realtime
    // processor, which stays there (only one can exist) until the dialog
    // closes or the plugin asks to be restarted.
    let live = Rc::new(Cell::new(false));
    let start_preview: Rc<dyn Fn()> = {
        let (plugin, live, range) = (plugin.clone(), live.clone(), range.clone());
        Rc::new(move || {
            if !live.get() {
                let r = plugin.borrow_mut().processor(ProcessMode::Realtime);
                match r {
                    Ok(p) => {
                        with(|s| {
                            if let Some(en) = s.engine.as_mut() {
                                en.stop();
                                en.set_processor(Some(Box::new(p)));
                            }
                        });
                        live.set(true);
                    }
                    Err(e) => {
                        with(|s| s.say(&e.to_string()));
                        return;
                    }
                }
            }
            with(|s| match s.engine.as_mut() {
                Some(en) => {
                    en.stop();
                    en.play(range.start, range.clone(), true);
                }
                None => s.say("No audio output device"),
            });
        })
    };
    let stop_preview: Rc<dyn Fn()> = Rc::new(|| {
        with(|s| {
            if let Some(en) = s.engine.as_mut() {
                en.stop();
            }
        });
    });
    {
        let p = start_preview.clone();
        preview_btn.on_click(move |_| p());
    }
    {
        let st = stop_preview.clone();
        stop_btn.on_click(move |_| {
            st();
            with(|s| s.say("Stopped"));
        });
    }
    {
        let (params, plugin, fill, sync) = (params.clone(), plugin.clone(), fill.clone(), sync.clone());
        reset_btn.on_click(move |_| {
            for p in params.borrow().iter() {
                plugin.borrow_mut().set_value(p.id, p.default);
            }
            fill();
            sync(true);
            mark_custom();
            with(|s| s.say("Defaults restored"));
        });
    }
    {
        let (start, stop) = (start_preview.clone(), stop_preview.clone());
        form.dlg.on_char_hook(move |e: WindowEventData| {
            let mut handled = false;
            if let WindowEventData::Keyboard(k) = &e
                && !k.control_down()
                && !k.alt_down()
            {
                match k.get_key_code().unwrap_or(0) {
                    WXK_F4 => {
                        start();
                        handled = true;
                    }
                    WXK_F8 => {
                        stop();
                        handled = true;
                    }
                    _ => {}
                }
            }
            e.skip(!handled);
        });
    }

    // The plugin's own window, from its button or (Settings) at once.
    let open_editor: OpenEditor = Rc::new(RefCell::new(None));
    let editor = {
        let (plugin, open, name, fill, sync) =
            (plugin.clone(), open_editor.clone(), desc.name.clone(), fill.clone(), sync.clone());
        let (start, stop) = (start_preview.clone(), stop_preview.clone());
        let dlg = form.dlg;
        move || {
            let end = show_editor(&dlg, &plugin, &name, &open, start.clone(), stop.clone());
            fill();
            sync(true);
            match end {
                EditorEnd::Apply => dlg.end_modal(ID_OK),
                EditorEnd::Cancel => dlg.end_modal(ID_CANCEL),
                EditorEnd::Back => list.set_focus(),
            }
        }
    };
    if let Some(b) = window_btn {
        let editor = editor.clone();
        b.on_click(move |_| editor());
    }
    // A one-shot timer opens it once the dialog is up.
    let opener = Timer::new(&form.dlg);
    if view == PluginView::Window && has_editor {
        let editor = editor.clone();
        opener.on_tick(move |_| editor());
        opener.start(50, true);
    }

    // Housekeeping: the plugin's main-thread work, values it changed
    // itself (its window, one setting moving another), restart requests,
    // and its window asking for a new size.
    let timer = Timer::new(&form.dlg);
    {
        let (plugin, params, current, live, fill, sync, refresh_row, open) =
            (plugin.clone(), params.clone(), current.clone(), live.clone(), fill.clone(), sync.clone(), refresh_row.clone(), open_editor.clone());
        let restart_play = Rc::new(Cell::new(false));
        let quiet = quiet_ticks.clone();
        let start = start_preview.clone();
        timer.on_tick(move |_| {
            let Ok(mut pl) = plugin.try_borrow_mut() else { return };
            let ev = pl.poll();
            let in_use = pl.processor_in_use();
            drop(pl);
            // Changes the plugin made itself (its window) after the quiet
            // spell that follows loading a preset: no preset any more.
            if quiet.get() > 0 {
                quiet.set(quiet.get() - 1);
            } else if !ev.changed.is_empty() {
                mark_custom();
            }
            if ev.params_changed {
                *params.borrow_mut() = shown(plugin.borrow().params());
                fill();
                sync(true);
            } else if !ev.changed.is_empty() {
                let ps: Vec<u32> = params.borrow().iter().map(|p| p.id).collect();
                for id in &ev.changed {
                    if let Some(i) = ps.iter().position(|p| p == id) {
                        refresh_row(i);
                        if i == current.get() {
                            sync(true);
                        }
                    }
                }
            }
            if ev.restart && live.get() {
                // A new processor once the engine has handed the old one back.
                let playing = with(|s| s.engine.as_ref().is_some_and(|en| en.state() != fastedit_engine::State::Stopped)).unwrap_or(false);
                with(|s| {
                    if let Some(en) = s.engine.as_mut() {
                        en.stop();
                        en.set_processor(None);
                    }
                });
                live.set(false);
                restart_play.set(playing);
            } else if restart_play.get() && !in_use {
                restart_play.set(false);
                start();
            }
            if let Some((w, h)) = ev.editor_resize
                && let Some((dlg, host)) = open.borrow().as_ref()
            {
                host.set_min_size(Size::new(w as i32, h as i32));
                dlg.fit();
                dlg.layout();
            }
        });
    }
    timer.start(30, false);

    // Focus opens on the presets if Settings put them first, else on the
    // parameters.
    if presets_first {
        preset_list.set_focus();
    } else {
        list.set_focus();
    }
    let ok = form.show();
    timer.stop();
    opener.stop();
    // Typed but not yet entered: take it.
    if ok {
        take_typed(false);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param(min: f64, max: f64, steps: u32) -> ParamInfo {
        ParamInfo {
            id: 1,
            name: "Gain".into(),
            unit: String::new(),
            group: String::new(),
            min,
            max,
            default: min,
            steps,
            is_enum: steps > 0,
            hidden: false,
            read_only: false,
            bypass: false,
        }
    }

    #[test]
    fn preset_labels_are_unique() {
        use fastedit_plugins::BuiltinPreset;
        let prog = |name: &str, index| Preset {
            name: name.into(),
            category: String::new(),
            kind: PresetKind::Builtin(BuiltinPreset::Vst3Program { param: 1, index, count: 9 }),
        };
        let file = |name: &str, cat: &str| Preset {
            name: name.into(),
            category: cat.into(),
            kind: PresetKind::File(PathBuf::from(format!("{cat}/{name}.vstpreset"))),
        };
        let ps = [prog("Hall", 0), file("Hall", ""), file("Hall", "Rooms"), prog("Init", 1), prog("Init", 2), prog("Custom", 3), prog("", 4)];
        let labels = preset_labels(&ps);
        assert_eq!(labels, ["Hall (built in)", "Hall (file)", "Hall (Rooms)", "Init (built in)", "Init (built in) (2)", "Custom preset", "preset"]);
        let e = preset_entries(ps.to_vec());
        assert_eq!(e[0], (CUSTOM.to_string(), None));
        assert_eq!(e.len(), 8);
    }

    #[test]
    fn rows_read_well() {
        assert_eq!(row_text("Cutoff ", &with_unit("1200", "Hz")), "Cutoff: 1200 Hz");
        assert_eq!(with_unit("-6.0 dB", "dB"), "-6.0 dB", "no unit twice");
        assert_eq!(with_unit("Low pass", ""), "Low pass");
    }

    #[test]
    fn only_settings_are_listed() {
        let mut hidden = param(0.0, 1.0, 0);
        hidden.hidden = true;
        let mut meter = param(0.0, 1.0, 0);
        meter.read_only = true;
        let mut bypass = param(0.0, 1.0, 1);
        bypass.bypass = true;
        let ps = [param(0.0, 1.0, 0), hidden, meter, bypass];
        assert_eq!(shown(&ps).len(), 1);
    }

    #[test]
    fn slider_positions() {
        // Continuous: 100 positions across the range.
        let p = param(-60.0, 12.0, 0);
        assert_eq!(slider_max(&p), 100);
        assert_eq!(slider_pos(&p, -60.0), 0);
        assert_eq!(slider_pos(&p, 12.0), 100);
        assert!((slider_value(&p, 50) - -24.0).abs() < 1e-9);
        // Stepped (VST3 list of 4 options, 0-1): one position per option.
        let s = param(0.0, 1.0, 3);
        assert_eq!(slider_max(&s), 3);
        assert_eq!(slider_pos(&s, 2.0 / 3.0), 2);
        assert!((slider_value(&s, 2) - 2.0 / 3.0).abs() < 1e-9);
        // CLAP stepped with a huge range: capped positions, still on steps.
        let big = param(0.0, 100_000.0, 100_000);
        assert_eq!(slider_max(&big), 10_000);
        assert_eq!(slider_value(&big, 1), 10.0);
    }

    #[test]
    fn numbers_in_text() {
        assert_eq!(leading_number("-6.5 dB"), Some(-6.5));
        assert_eq!(leading_number("Ratio 4:1"), Some(4.0));
        assert_eq!(leading_number("1,5 s"), Some(1.5));
        assert_eq!(leading_number("+3"), Some(3.0));
        assert_eq!(leading_number("Off"), None);
    }

    #[test]
    fn typed_numbers_are_found_through_the_plugins_text() {
        // A VST3-style 0..1 value shown as -60..+12 dB.
        let show = |v: f64| Some(-60.0 + 72.0 * v);
        let v = find_value(0.0, 1.0, -6.0, show).unwrap();
        assert!((show(v).unwrap() - -6.0).abs() < 1e-6, "{v}");
        // Past the ends: the end.
        assert_eq!(find_value(0.0, 1.0, 50.0, show), Some(1.0));
        // Falling text, and an end with no number ("-inf").
        let falling = |v: f64| if v == 0.0 { None } else { Some(20.0 * (1.0 - v)) };
        let v = find_value(0.0, 1.0, 5.0, falling).unwrap();
        assert!((falling(v).unwrap() - 5.0).abs() < 1e-6, "{v}");
        // No numbers to go by.
        assert_eq!(find_value(0.0, 1.0, 1.0, |_| None), None);
    }
}
