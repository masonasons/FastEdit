//! Generic, accessible parameter dialog for any effect, with realtime
//! preview: F4 loops the selection through the effect, F8 stops. Parameter
//! changes are sent to the audio thread as they happen.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use fastedit_core::Audio;
use fastedit_dsp::{Ctx, Effect, ParamKind, Render, prepare_ctx};
use wxdragon::prelude::*;

use crate::dialogs::Form;
use crate::generate::{NEW_CHANNELS, NEW_RATE, Placement};
use crate::state::with;

thread_local! {
    /// Last values used per effect (kept in effects.ini), so dialogs reopen
    /// where you left them. Loaded on first use.
    static LAST: RefCell<Option<HashMap<String, Vec<f32>>>> = const { RefCell::new(None) };
    /// Last generator length (seconds), shared by all generators.
    static GEN_SECONDS: std::cell::Cell<f64> = const { std::cell::Cell::new(2.0) };
    /// The last effect applied, with its settings (Repeat / Reopen Last Effect).
    static LAST_APPLIED: RefCell<Option<(&'static dyn Effect, Vec<f32>)>> = const { RefCell::new(None) };
}

/// Edit > Repeat Last Effect (Ctrl+R): apply the last effect again with the
/// same settings to the selection (or whole sound), without its dialog.
pub fn repeat_last() {
    let Some((effect, values)) = LAST_APPLIED.with(|l| l.borrow().clone()) else {
        with(|s| s.say("No effect to repeat yet"));
        return;
    };
    let Some(Some((audio, range))) = with(|s| {
        if !s.need_doc() {
            return None;
        }
        s.stop_for_edit();
        let d = s.doc.as_ref().unwrap();
        Some((d.audio().clone(), d.target_range()))
    }) else {
        return;
    };
    if range.is_empty() {
        with(|s| s.say("Nothing to process"));
        return;
    }
    apply(effect, &values, &audio, range);
}

/// Reopen Last Effect (Ctrl+Shift+R): the last effect's dialog, with its
/// last settings (whatever "Effects open with the settings you last used"
/// says: that's the point of this command).
pub fn reopen_last() {
    match LAST_APPLIED.with(|l| l.borrow().clone()) {
        Some((effect, values)) => run_with(effect, Some(values)),
        None => {
            with(|s| s.say("No effect used yet"));
        }
    }
}

/// The values `effect` was last used with, if any.
fn last_values(id: &str) -> Option<Vec<f32>> {
    LAST.with(|l| l.borrow_mut().get_or_insert_with(crate::presets::load_last).get(id).cloned())
}

/// Remember `values` for `effect` (and save them for next time).
fn remember(id: &str, values: &[f32]) {
    LAST.with(|l| {
        let mut l = l.borrow_mut();
        let map = l.get_or_insert_with(crate::presets::load_last);
        map.insert(id.to_string(), values.to_vec());
        crate::presets::save_last(map);
    });
}

/// What an entry in the Preset list is.
#[derive(Clone)]
enum PresetEntry {
    /// "Custom": the values as they are.
    Custom,
    /// One of the effect's own presets (index into `presets()`).
    Builtin(usize),
    /// One of yours.
    User(crate::presets::UserPreset),
}

/// The Preset list's entries: Custom, the built-in presets, then yours.
fn preset_entries(effect: &'static dyn Effect) -> Vec<(String, PresetEntry)> {
    let builtins = effect.presets();
    let mut out = vec![("Custom".to_string(), PresetEntry::Custom)];
    out.extend(builtins.iter().enumerate().map(|(i, p)| (p.name.to_string(), PresetEntry::Builtin(i))));
    for p in crate::presets::list(effect) {
        // Yours are marked when they share a built-in's name.
        let label = if builtins.iter().any(|b| b.name.eq_ignore_ascii_case(&p.name)) {
            format!("{} (yours)", p.name)
        } else {
            p.name.clone()
        };
        out.push((label, PresetEntry::User(p)));
    }
    out
}

fn entry_values(effect: &'static dyn Effect, e: &PresetEntry) -> Option<Vec<f32>> {
    match e {
        PresetEntry::Custom => None,
        PresetEntry::Builtin(i) => effect.presets().get(*i).map(|p| p.values.to_vec()),
        PresetEntry::User(p) => Some(p.values.clone()),
    }
}

/// Close enough to be the same settings (controls round to their
/// display precision).
fn same_values(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() <= 1e-3 * a.abs().max(b.abs()).max(1.0))
}

/// Select the item reading `text` in a (sorted) list.
fn select_text(list: ListBox, text: &str) {
    if let Some(i) = (0..list.get_count()).find(|&i| list.get_string(i).as_deref() == Some(text)) {
        list.set_selection(i, true);
    }
}

/// The preset entry selected in the (sorted) list, found by its text.
fn selected_entry(list: ListBox, entries: &[(String, PresetEntry)]) -> Option<PresetEntry> {
    let text = list.get_string_selection()?;
    entries.iter().find(|(n, _)| *n == text).map(|e| e.1.clone())
}

/// Ask for a new preset's name. None if cancelled.
fn ask_preset_name(parent: &Dialog) -> Option<String> {
    let form = Form::new(parent, "Add Preset");
    let name = form.text("Preset name", "");
    form.finish_layout(&[]);
    name.set_focus();
    loop {
        if !form.show() {
            return None;
        }
        let n = name.get_value().trim().to_string();
        if !n.is_empty() {
            return Some(n);
        }
        with(|s| s.say("Type a name for the preset"));
        name.set_focus();
    }
}

/// How much of the selection a whole-selection effect's preview renders.
const OFFLINE_PREVIEW_SECS: f64 = 20.0;
/// Wait this long after a setting changes before re-rendering that preview.
const OFFLINE_RERENDER_MS: u64 = 350;

/// What the dialog works on.
enum Target<'a> {
    /// Process `range` of `audio`.
    Effect { audio: &'a Audio, range: Range<usize> },
    /// Write a new signal at this format; the dialog adds Length and,
    /// when a sound is open, Placement.
    Generator { rate: u32, channels: usize, has_doc: bool, has_sel: bool },
}

/// A generator dialog's extra choices.
struct GenChoice {
    seconds: f64,
    placement: Placement,
}

#[derive(Clone)]
enum Control {
    Number(crate::number::NumberField),
    Choice(Choice),
    Toggle(CheckBox),
}

impl Control {
    fn value(&self) -> f32 {
        match self {
            Control::Number(s) => s.value() as f32,
            Control::Choice(c) => c.get_selection().unwrap_or(0) as f32,
            Control::Toggle(c) => {
                if c.is_checked() {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
    fn show(&self, on: bool) {
        match self {
            Control::Number(s) => s.text.show(on),
            Control::Choice(c) => c.show(on),
            Control::Toggle(c) => c.show(on),
        }
    }
    fn focus(&self) {
        match self {
            Control::Number(s) => s.set_focus(),
            Control::Choice(c) => c.set_focus(),
            Control::Toggle(c) => c.set_focus(),
        }
    }
    fn set(&self, v: f32) {
        match self {
            Control::Number(s) => s.set_value(v as f64),
            Control::Choice(c) => c.set_selection(v.max(0.0) as u32),
            Control::Toggle(c) => c.set_value(v >= 0.5),
        }
    }
}

pub fn run(effect: &'static dyn Effect) {
    run_with(effect, None);
}

/// The effect's dialog (opening with `initial` if given), then apply.
fn run_with(effect: &'static dyn Effect, initial: Option<Vec<f32>>) {
    let Some(Some((frame, audio, range))) = with(|s| {
        if !s.need_doc() {
            return None;
        }
        s.stop_for_edit();
        let d = s.doc.as_ref().unwrap();
        Some((s.frame, d.audio().clone(), d.target_range()))
    }) else {
        return;
    };
    if range.is_empty() {
        with(|s| s.say("Nothing to process"));
        return;
    }
    let values = if effect.params().is_empty() {
        Vec::new()
    } else {
        match show(frame, effect, Target::Effect { audio: &audio, range: range.clone() }, initial) {
            Some((v, _)) => v,
            None => {
                with(|s| s.say("Cancelled"));
                return;
            }
        }
    };
    apply(effect, &values, &audio, range);
}

/// Tools menu generators (tone, FM): dialog, then generate and place.
pub fn run_generator(g: &'static dyn Effect) {
    let Some((frame, rate, channels, has_doc, has_sel)) = with(|s| {
        s.stop_for_edit();
        match s.doc.as_ref() {
            Some(d) => (s.frame, d.rate(), d.channels(), true, !d.selection().is_empty()),
            None => (s.frame, NEW_RATE, NEW_CHANNELS, false, false),
        }
    }) else {
        return;
    };
    let Some((values, Some(choice))) = show(frame, g, Target::Generator { rate, channels, has_doc, has_sel }, None) else {
        with(|s| s.say("Cancelled"));
        return;
    };
    let frames = (choice.seconds * rate as f64).round() as usize;
    let name = g.plain_name().trim_end_matches("...").to_string();
    let result = crate::progress::run(&format!("Generating {name}"), move |p| {
        fastedit_dsp::generate_with(g, &values, rate, channels, frames, p)
    });
    match result {
        Ok(audio) => crate::generate::place(&name, audio, choice.placement),
        Err(_) => {
            with(|s| s.say("Cancelled"));
        }
    }
}

fn apply(effect: &'static dyn Effect, values: &[f32], audio: &Audio, range: Range<usize>) {
    LAST_APPLIED.with(|l| *l.borrow_mut() = Some((effect, values.to_vec())));
    let name = effect.plain_name();
    let result = {
        let (values, audio) = (values.to_vec(), audio.clone());
        crate::progress::run(&format!("Applying {name}"), move |p| {
            fastedit_dsp::apply_with(effect, &values, &audio, range, p)
        })
    };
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

fn show(
    frame: Frame,
    effect: &'static dyn Effect,
    target: Target,
    initial: Option<Vec<f32>>,
) -> Option<(Vec<f32>, Option<GenChoice>)> {
    let specs = effect.params();
    let remembered = with(|s| s.settings.remember_effect_settings).unwrap_or(true);
    let initial = initial
        .or_else(|| remembered.then(|| last_values(effect.id())).flatten())
        .filter(|v| v.len() == specs.len())
        .unwrap_or_else(|| effect.defaults());

    let form = Form::new(&frame, &effect.plain_name());
    // The Presets list, with Add and Remove right after it: Custom, the
    // built-in ones and yours, sorted (type to jump). Picking one fills in
    // the settings. Entries are found by their text, since sorting moves
    // them. It comes after the settings unless Settings put it first.
    let presets_first = with(|s| s.settings.presets_first).unwrap_or(false);
    let entries: Rc<RefCell<Vec<(String, PresetEntry)>>> = Rc::new(RefCell::new(preset_entries(effect)));
    let make_presets = || {
        let list = (!specs.is_empty()).then(|| {
            let e = entries.borrow();
            let names: Vec<&str> = e.iter().map(|(n, _)| n.as_str()).collect();
            let list = form.sorted_list("Presets", &names);
            let current = e
                .iter()
                .find(|(_, x)| entry_values(effect, x).is_some_and(|v| same_values(&v, &initial)))
                .map_or("Custom", |(n, _)| n.as_str());
            select_text(list, current);
            list
        });
        let add = list.map(|_| Button::builder(&form.dlg).with_label("A&dd Preset...").build());
        let remove = list.map(|_| Button::builder(&form.dlg).with_label("Remo&ve Preset").build());
        if let (Some(a), Some(r)) = (add, remove) {
            form.button_row(&[a, r]);
        }
        (list, add, remove)
    };
    let early_presets = presets_first.then(make_presets);
    let mut labels: Vec<Option<StaticText>> = Vec::new();
    let controls: Vec<Control> = specs
        .iter()
        .zip(&initial)
        .map(|(p, &v)| {
            let label = if p.unit.is_empty() { p.name.to_string() } else { format!("{} ({})", p.name, p.unit) };
            match p.kind {
                ParamKind::Number { min, max, step, digits } => Control::Number(form.number_limited(
                    &label,
                    min as f64,
                    max as f64,
                    (p.limit_min as f64, p.limit_max as f64),
                    v as f64,
                    step as f64,
                    digits,
                )),
                ParamKind::Choice(opts) => Control::Choice(form.choice(&label, opts, v as usize)),
                ParamKind::Toggle => Control::Toggle(form.checkbox(&label, v >= 0.5)),
            }
        })
        .inspect(|_| labels.push(form.last_label()))
        .collect();

    // Generators: how long, and where the result goes.
    let gen_format = match &target {
        Target::Generator { rate, channels, .. } => Some((*rate, *channels)),
        Target::Effect { .. } => None,
    };
    let length = gen_format.map(|_| form.number("Length (seconds)", 0.01, 3600.0, GEN_SECONDS.with(|c| c.get()), 0.5, 3));
    let placement = match &target {
        Target::Generator { has_doc: true, has_sel, .. } => {
            Some(form.choice("Placement", &Placement::LABELS, Placement::default_for(*has_sel)))
        }
        _ => None,
    };

    let (preset_choice, add_btn, remove_btn) = early_presets.unwrap_or_else(make_presets);

    let previewable = true;
    let preview_btn = Button::builder(&form.dlg).with_label("&Preview (F4)").build();
    let stop_btn = Button::builder(&form.dlg).with_label("S&top (F8)").build();
    let reset_btn = Button::builder(&form.dlg).with_label("&Reset").build();
    form.finish_layout(&[preview_btn, stop_btn, reset_btn]);

    // Show only the controls that apply to the current values (e.g. Time's
    // Semitones only in Rate mode). Hidden controls are skipped by Tab.
    let shown: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(vec![true; specs.len()]));
    let apply_visibility = {
        let (controls, labels, shown) = (controls.clone(), labels.clone(), shown.clone());
        let form_dlg = form.dlg;
        move |vals: &[f32]| {
            let mut changed = false;
            let mut shown = shown.borrow_mut();
            for (i, spec) in specs.iter().enumerate() {
                let Some(f) = spec.visible else { continue };
                let on = f(vals);
                if shown[i] != on {
                    shown[i] = on;
                    changed = true;
                    controls[i].show(on);
                    if let Some(l) = &labels[i] {
                        l.show(on);
                    }
                }
            }
            if changed {
                form_dlg.layout();
            }
        }
    };
    apply_visibility(&initial);

    // Whole-selection effects (Time, Pitch, Reverse) can't run live: preview
    // renders the start of the selection and plays that, and re-renders a
    // moment after a setting changes.
    let offline_src: Option<(Audio, Range<usize>)> = match &target {
        Target::Effect { audio, range } if effect.render() == Render::Offline => {
            let max = (OFFLINE_PREVIEW_SECS * audio.rate() as f64) as usize;
            Some(((*audio).clone(), range.start..range.end.min(range.start + max)))
        }
        _ => None,
    };
    let offline_preview: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let offline_rendered: Rc<RefCell<Option<Vec<f32>>>> = Rc::new(RefCell::new(None));
    let offline_changed_at: Rc<Cell<Option<std::time::Instant>>> = Rc::new(Cell::new(None));
    // Render `vals` and play from `frac` of the way through the preview.
    let play_offline = {
        let (offline_src, offline_rendered, offline_preview) =
            (offline_src.clone(), offline_rendered.clone(), offline_preview.clone());
        move |vals: &[f32], frac: f64| {
            let Some((src, clip)) = &offline_src else { return };
            let rendered = {
                let _busy = BusyCursor::new(None);
                fastedit_dsp::apply(effect, vals, src, clip.clone())
            };
            *offline_rendered.borrow_mut() = Some(vals.to_vec());
            offline_preview.set(true);
            let len = rendered.audio.len();
            if len == 0 {
                return;
            }
            let from = ((frac.clamp(0.0, 1.0) * len as f64) as usize).min(len - 1);
            let start = clip.start;
            with(|s| {
                // Channels outside the channel selection stay as they are.
                let audio = match &s.doc {
                    Some(d) => d.keep_unselected(start, &rendered.audio),
                    None => rendered.audio,
                };
                match s.engine.as_mut() {
                    Some(en) => {
                        en.stop();
                        en.set_processor(None);
                        en.set_source(std::sync::Arc::new(audio));
                        en.play(from, 0..len, true);
                    }
                    None => s.say("No audio output device"),
                }
            });
        }
    };

    let read = {
        let controls = controls.clone();
        move || controls.iter().zip(specs).map(|(c, p)| p.clamp(c.value())).collect::<Vec<f32>>()
    };
    // Effects preview the selection; generators preview over silence of the
    // chosen length (built when preview starts, so Length changes apply).
    let effect_ctx: Option<(Rc<Ctx>, Range<usize>)> = match &target {
        Target::Effect { audio, range } => Some((Rc::new(prepare_ctx(audio, range.clone())), range.clone())),
        Target::Generator { .. } => None,
    };
    let sent: Rc<RefCell<Vec<f32>>> = Rc::new(RefCell::new(initial.clone()));

    let start_preview = {
        let (read, sent, effect_ctx, length) = (read.clone(), sent.clone(), effect_ctx.clone(), length.clone());
        let (play_offline, offline) = (play_offline.clone(), offline_src.is_some());
        move || {
            if !previewable {
                return;
            }
            let vals = read();
            *sent.borrow_mut() = vals.clone();
            if offline {
                play_offline(&vals, 0.0);
                return;
            }
            // Generators: a silent source of the chosen length to write over.
            let gen_source = match (gen_format, &length) {
                (Some((rate, channels)), Some(len)) => {
                    let frames = ((len.value() * rate as f64).round() as usize).max(1);
                    Some(Audio::silence(rate, channels, frames))
                }
                _ => None,
            };
            let (ctx, range) = match (&effect_ctx, &gen_source) {
                (Some((ctx, range)), _) => ((**ctx).clone(), range.clone()),
                (None, Some(src)) => (prepare_ctx(src, 0..src.len()), 0..src.len()),
                (None, None) => return,
            };
            let proc = effect.create(&ctx, &vals);
            with(|s| match s.engine.as_mut() {
                Some(en) => {
                    en.stop();
                    if let Some(src) = gen_source {
                        en.set_source(std::sync::Arc::new(src));
                    }
                    en.set_processor(Some(proc));
                    en.set_params(&vals);
                    en.play(range.start, range.clone(), true);
                }
                None => s.say("No audio output device"),
            });
        }
    };
    let stop_preview = {
        let offline_preview = offline_preview.clone();
        move || {
            offline_preview.set(false);
            with(|s| {
                if let Some(en) = s.engine.as_mut() {
                    en.stop();
                }
            });
        }
    };

    {
        let start = start_preview.clone();
        preview_btn.on_click(move |_| start());
    }
    {
        let stop = stop_preview.clone();
        stop_btn.on_click(move |_| {
            stop();
            with(|s| s.say("Stopped"));
        });
    }
    {
        let controls = controls.clone();
        reset_btn.on_click(move |_| {
            for (c, p) in controls.iter().zip(specs) {
                c.set(p.default);
            }
            with(|s| s.say("Defaults restored"));
        });
    }
    {
        let start = start_preview.clone();
        form.dlg.on_char_hook(move |e: WindowEventData| {
            let mut handled = false;
            if let WindowEventData::Keyboard(k) = &e {
                if !k.control_down() && !k.alt_down() {
                    match k.get_key_code().unwrap_or(0) {
                        WXK_F4 => {
                            start();
                            handled = true;
                        }
                        WXK_F8 => {
                            stop_preview();
                            handled = true;
                        }
                        _ => {}
                    }
                }
            }
            e.skip(!handled);
        });
    }

    // Values as read back right after a preset was applied (controls round
    // to their display precision), so hand edits can be told apart.
    let applied: Rc<RefCell<Option<Vec<f32>>>> = Rc::new(RefCell::new(
        preset_choice
            .and_then(|l| selected_entry(l, &entries.borrow()))
            .filter(|e| !matches!(e, PresetEntry::Custom))
            .map(|_| read()),
    ));
    if let Some(pc) = preset_choice {
        let (controls, read, applied, entries) = (controls.clone(), read.clone(), applied.clone(), entries.clone());
        pc.on_selection_changed(move |_| {
            let entry = selected_entry(pc, &entries.borrow());
            let Some(values) = entry.and_then(|e| entry_values(effect, &e)) else {
                *applied.borrow_mut() = None;
                return;
            };
            for (c, &v) in controls.iter().zip(&values) {
                c.set(v);
            }
            *applied.borrow_mut() = Some(read());
        });
    }
    // Refill the Preset list (after adding or removing one), selecting the
    // entry `select` picks.
    let refill = {
        let entries = entries.clone();
        move |pc: ListBox, select: &dyn Fn(&PresetEntry) -> bool| {
            let fresh = preset_entries(effect);
            let names: Vec<&str> = fresh.iter().map(|(n, _)| n.as_str()).collect();
            pc.set_items(&names);
            let pick = fresh.iter().find(|(_, e)| select(e)).map_or("Custom", |(n, _)| n.as_str());
            select_text(pc, pick);
            drop(names);
            *entries.borrow_mut() = fresh;
        }
    };
    if let (Some(pc), Some(add)) = (preset_choice, add_btn) {
        let (read, applied, refill, entries) = (read.clone(), applied.clone(), refill.clone(), entries.clone());
        let dlg = form.dlg;
        add.on_click(move |_| {
            let Some(name) = ask_preset_name(&dlg) else { return };
            let exists = entries
                .borrow()
                .iter()
                .any(|(_, e)| matches!(e, PresetEntry::User(p) if crate::presets::file_stem(&p.name).eq_ignore_ascii_case(&crate::presets::file_stem(&name))));
            if exists {
                let msg = format!("You already have a preset called {name}. Replace it?");
                let r = MessageDialog::builder(&dlg, &msg, "Add Preset")
                    .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion)
                    .build()
                    .show_modal();
                if r != ID_YES {
                    pc.set_focus();
                    return;
                }
            }
            let vals = read();
            match crate::presets::save(effect, &name, &vals) {
                Ok(path) => {
                    refill(pc, &|e| matches!(e, PresetEntry::User(p) if p.path == path));
                    *applied.borrow_mut() = Some(read());
                    with(|s| s.say(&format!("Preset {name} saved")));
                }
                Err(e) => {
                    with(|s| s.say(&format!("Could not save the preset: {e}")));
                }
            }
            pc.set_focus();
        });
    }
    if let (Some(pc), Some(remove)) = (preset_choice, remove_btn) {
        let (applied, refill, entries) = (applied.clone(), refill.clone(), entries.clone());
        let dlg = form.dlg;
        remove.on_click(move |_| {
            let entry = selected_entry(pc, &entries.borrow());
            let p = match entry {
                Some(PresetEntry::User(p)) => p,
                Some(PresetEntry::Builtin(_)) => {
                    with(|s| s.say("Built-in presets can't be removed; choose one of yours"));
                    return;
                }
                _ => {
                    with(|s| s.say("Choose one of your presets in the Presets list first"));
                    return;
                }
            };
            let msg = format!("Remove the preset {}?", p.name);
            let r = MessageDialog::builder(&dlg, &msg, "Remove Preset")
                .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion)
                .build()
                .show_modal();
            if r != ID_YES {
                pc.set_focus();
                return;
            }
            match std::fs::remove_file(&p.path) {
                Ok(()) => {
                    refill(pc, &|e| matches!(e, PresetEntry::Custom));
                    *applied.borrow_mut() = None;
                    with(|s| s.say(&format!("Preset {} removed", p.name)));
                }
                Err(e) => {
                    with(|s| s.say(&format!("Could not remove the preset: {e}")));
                }
            }
            pc.set_focus();
        });
    }

    // Push parameter changes to the preview as they happen (arrows, typing,
    // choice changes). Polling the controls catches every edit path.
    let timer = Timer::new(&form.dlg);
    {
        let (read, sent, applied) = (read.clone(), sent.clone(), applied.clone());
        let (offline_preview, offline_rendered, offline_changed_at, play_offline) =
            (offline_preview.clone(), offline_rendered.clone(), offline_changed_at.clone(), play_offline.clone());
        timer.on_tick(move |_| {
            let vals = read();
            // Offline preview: re-render once the values have settled.
            if offline_preview.get() && offline_rendered.borrow().as_deref() != Some(vals.as_slice()) {
                match offline_changed_at.get() {
                    None => offline_changed_at.set(Some(std::time::Instant::now())),
                    Some(t) if t.elapsed() >= std::time::Duration::from_millis(OFFLINE_RERENDER_MS) => {
                        offline_changed_at.set(None);
                        let frac = with(|s| {
                            s.engine.as_ref().map_or(0.0, |en| {
                                let len = en.source_len().max(1);
                                en.position() as f64 / len as f64
                            })
                        })
                        .unwrap_or(0.0);
                        play_offline(&vals, frac);
                    }
                    Some(_) => {}
                }
            }
            if *sent.borrow() != vals {
                apply_visibility(&vals);
                // Editing a value by hand leaves the chosen preset: show Custom.
                if let Some(pc) = preset_choice {
                    let edited = applied.borrow().as_ref().is_some_and(|a| *a != vals);
                    if edited {
                        *applied.borrow_mut() = None;
                        select_text(pc, "Custom");
                    }
                }
                with(|s| {
                    if let Some(en) = s.engine.as_mut() {
                        en.set_params(&vals);
                    }
                });
                *sent.borrow_mut() = vals;
            }
        });
    }
    timer.start(30, false);

    // Focus starts on whatever comes first: the Presets list if Settings
    // put it first, otherwise the first setting.
    match (presets_first, preset_choice, controls.first()) {
        (true, Some(list), _) => list.set_focus(),
        (_, _, Some(first)) => first.focus(),
        _ => {}
    }
    let ok = form.show();
    timer.stop();
    let vals = read();
    with(|s| {
        if let Some(en) = s.engine.as_mut() {
            en.stop();
            en.set_processor(None);
        }
        // A generator preview swapped the engine's source; give it the
        // sound back.
        if gen_format.is_some() || offline_src.is_some() {
            s.sync_engine();
        }
    });
    if !ok {
        return None;
    }
    remember(effect.id(), &vals);
    let generator = length.map(|len| {
        let seconds = len.value();
        GEN_SECONDS.with(|c| c.set(seconds));
        let placement = placement
            .and_then(|c| c.get_selection())
            .and_then(|i| Placement::ALL.get(i as usize).copied())
            .unwrap_or(Placement::Insert);
        GenChoice { seconds, placement }
    });
    Some((vals, generator))
}
