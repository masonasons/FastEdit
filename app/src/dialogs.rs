//! Small accessible forms: every control has a visible label created
//! immediately before it (the native label association Windows screen
//! readers use) plus an explicit accessible name for VoiceOver and Orca.

use fastedit_core::time::{self, parse_time};
use fastedit_core::{Audio, Document};
use wxdragon::prelude::*;

use crate::number::NumberField;
use crate::state::with;

pub struct Form {
    pub dlg: Dialog,
    grid: FlexGridSizer,
    root: BoxSizer,
    /// The label made for the most recent control (None after a checkbox,
    /// which carries its own), so callers can hide it with its control.
    last_label: std::cell::RefCell<Option<StaticText>>,
}

impl Form {
    pub fn new(parent: &dyn WxWidget, title: &str) -> Self {
        let dlg = Dialog::builder(parent, title).with_style(DialogStyle::DefaultDialogStyle).build();
        let grid = FlexGridSizer::builder(0, 2).with_gap(Size::new(8, 8)).build();
        grid.add_growable_col(1, 1);
        let root = BoxSizer::builder(Orientation::Vertical).build();
        Form { dlg, grid, root, last_label: std::cell::RefCell::new(None) }
    }

    fn label(&self, text: &str) {
        let l = StaticText::builder(&self.dlg).with_label(&format!("{text}:")).build();
        self.grid.add(&l, 0, SizerFlag::AlignCenterVertical, 0);
        *self.last_label.borrow_mut() = Some(l);
    }

    /// The label created for the last control added (None for checkboxes).
    pub fn last_label(&self) -> Option<StaticText> {
        self.last_label.borrow().clone()
    }

    pub fn text(&self, label: &str, value: &str) -> TextCtrl {
        self.label(label);
        let t = TextCtrl::builder(&self.dlg).with_value(value).build();
        t.set_accessibility_label(label);
        self.grid.add(&t, 1, SizerFlag::Expand, 0);
        t
    }

    /// A multi-line edit field. Enter adds a line; Tab moves on.
    pub fn multiline(&self, label: &str, value: &str) -> TextCtrl {
        self.label(label);
        let t = TextCtrl::builder(&self.dlg)
            .with_value(value)
            .with_style(TextCtrlStyle::MultiLine)
            .with_size(Size::new(420, 120))
            .build();
        t.set_accessibility_label(label);
        self.grid.add(&t, 1, SizerFlag::Expand, 0);
        t
    }

    pub fn choice(&self, label: &str, options: &[&str], selected: usize) -> Choice {
        self.label(label);
        let c = Choice::builder(&self.dlg).with_choices(options.iter().map(|s| s.to_string()).collect()).build();
        c.set_selection(selected as u32);
        c.set_accessibility_label(label);
        self.grid.add(&c, 1, SizerFlag::Expand, 0);
        c
    }

    pub fn number(&self, label: &str, min: f64, max: f64, value: f64, step: f64, digits: u32) -> NumberField {
        self.number_limited(label, min, max, (min, max), value, step, digits)
    }

    /// A number field accepting typed values out to `limits`.
    #[allow(clippy::too_many_arguments)]
    pub fn number_limited(
        &self,
        label: &str,
        min: f64,
        max: f64,
        limits: (f64, f64),
        value: f64,
        step: f64,
        digits: u32,
    ) -> NumberField {
        self.label(label);
        let n = NumberField::with_limits(&self.dlg, label, min, max, limits, value, step, digits);
        self.grid.add(&n.text, 1, SizerFlag::Expand, 0);
        n
    }

    /// A sorted list box (type several letters to jump, as in the Keyboard
    /// Shortcuts list), `items` in any order.
    pub fn sorted_list(&self, label: &str, items: &[&str]) -> ListBox {
        self.label(label);
        let l = ListBox::builder(&self.dlg).with_style(ListBoxStyle::Sort).with_size(Size::new(300, 110)).build();
        l.set_items(items);
        l.set_accessibility_label(label);
        self.grid.add(&l, 1, SizerFlag::Expand, 0);
        l
    }

    /// A row of buttons in the form, under the control before them.
    pub fn button_row(&self, buttons: &[Button]) {
        self.grid.add_spacer(0);
        *self.last_label.borrow_mut() = None;
        let row = BoxSizer::builder(Orientation::Horizontal).build();
        for b in buttons {
            row.add(b, 0, SizerFlag::Right, 8);
        }
        self.grid.add_sizer(&row, 1, SizerFlag::Expand, 0);
    }

    pub fn checkbox(&self, label: &str, value: bool) -> CheckBox {
        // Checkboxes carry their own label; keep the two-column grid aligned.
        self.grid.add_spacer(0);
        *self.last_label.borrow_mut() = None;
        let c = CheckBox::builder(&self.dlg).with_label(label).build();
        c.set_value(value);
        self.grid.add(&c, 1, SizerFlag::Expand, 0);
        c
    }

    /// Lay out with `extra` buttons before OK/Cancel and show modally.
    pub fn finish_layout(&self, extra: &[Button]) {
        self.root.add_sizer(&self.grid, 1, SizerFlag::Expand | SizerFlag::All, 12);
        let row = BoxSizer::builder(Orientation::Horizontal).build();
        for b in extra {
            row.add(b, 0, SizerFlag::Right | SizerFlag::Left, 4);
        }
        row.add_stretch_spacer(1);
        let ok = Button::builder(&self.dlg).with_id(ID_OK).with_label("OK").build();
        let cancel = Button::builder(&self.dlg).with_id(ID_CANCEL).with_label("Cancel").build();
        ok.set_default();
        row.add(&ok, 0, SizerFlag::Left, 4);
        row.add(&cancel, 0, SizerFlag::Left, 4);
        self.root.add_sizer(&row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 12);
        self.dlg.set_sizer_and_fit(self.root, true);
        self.dlg.centre();
    }

    pub fn show(&self) -> bool {
        self.dlg.show_modal() == ID_OK
    }
}

impl Drop for Form {
    fn drop(&mut self) {
        self.dlg.destroy();
    }
}

fn frame() -> Option<Frame> {
    with(|s| s.frame)
}

/// Speak a validation error and focus the offending field.
fn invalid(msg: &str, field: &dyn WxWidget) {
    with(|s| s.say(msg));
    field.set_focus();
}

/// File > New: a silent sound, added alongside the open ones.
pub fn new_sound() {
    let Some(f) = frame() else { return };
    let rates = ["8000", "11025", "16000", "22050", "32000", "44100", "48000", "88200", "96000", "176400", "192000"];
    let form = Form::new(&f, "New Sound");
    let rate = form.choice("Sample rate (hertz)", &rates, 5);
    let chans = form.choice("Channels", &["Mono", "Stereo"], 1);
    let len = form.text("Length (for example 1:30 or 10s)", "0");
    form.finish_layout(&[]);
    loop {
        if !form.show() {
            return;
        }
        let r: u32 = rates[rate.get_selection().unwrap_or(5) as usize].parse().unwrap();
        let ch = chans.get_selection().unwrap_or(1) as usize + 1;
        match parse_time(&len.get_value(), r) {
            Some(frames) => {
                let doc = Document::new(Audio::silence(r, ch, frames), None);
                with(|s| {
                    s.add_doc(doc);
                    s.say("New sound");
                });
                return;
            }
            None => invalid("Length is not a valid time", &len),
        }
    }
}

/// A marker position as text: a clock time, or a plain sample number.
fn format_position(frames: usize, rate: u32, samples: bool) -> String {
    if samples { frames.to_string() } else { time::format_clock(frames as f64 / rate as f64) }
}

/// Read a marker position: in samples mode a plain number is samples; any
/// mode also takes the other forms parse_time knows (1:23.5, 83.5s, 500ms,
/// 12345 samples).
fn parse_position(text: &str, rate: u32, samples: bool) -> Option<usize> {
    if samples && let Ok(n) = text.trim().parse::<usize>() {
        return Some(n);
    }
    parse_time(text, rate)
}

/// Edit > Set Markers: type the start and finish, as times or (GoldWave's
/// "sample based range") sample numbers.
pub fn set_markers() {
    let Some((f, rate, sel, fmt)) =
        with(|s| (s.frame, s.rate(), s.doc.as_ref().map(|d| d.selection()), s.time_format()))
    else {
        return;
    };
    let Some(sel) = sel else {
        with(|s| s.say("No sound open"));
        return;
    };
    let in_samples = fmt == time::TimeFormat::Samples;
    let form = Form::new(&f, "Set Markers");
    let units = form.choice("Positions in", &["Time", "Samples"], in_samples as usize);
    let start = form.text("Start", &format_position(sel.start, rate, in_samples));
    let end = form.text("Finish", &format_position(sel.end, rate, in_samples));
    form.finish_layout(&[]);
    // Switching units rewrites what's typed in the new units.
    let samples = std::rc::Rc::new(std::cell::Cell::new(in_samples));
    {
        let samples = samples.clone();
        units.on_selection_changed(move |_| {
            let now = units.get_selection() == Some(1);
            let was = samples.replace(now);
            if now != was {
                for field in [start, end] {
                    if let Some(fr) = parse_position(&field.get_value(), rate, was) {
                        field.set_value(&format_position(fr, rate, now));
                    }
                }
            }
        });
    }
    start.set_focus();
    loop {
        if !form.show() {
            return;
        }
        let s = samples.get();
        let (Some(a), Some(b)) = (parse_position(&start.get_value(), rate, s), parse_position(&end.get_value(), rate, s))
        else {
            let msg = if s { "Enter sample numbers like 44100" } else { "Enter times like 1:23.5, 83.5s or 500ms" };
            invalid(msg, &start);
            continue;
        };
        with(|s| {
            let d = s.doc.as_mut().unwrap();
            d.set_selection(a, b);
            let sel = d.selection();
            let msg = format!("Selection {} to {}", s.fmt(sel.start), s.fmt(sel.end));
            s.update_status();
            s.say(&msg);
        });
        return;
    }
}

/// Control > Go To: a time or (Positions in: Samples) a sample number.
pub fn go_to() {
    let Some((f, rate, here, fmt)) = with(|s| (s.frame, s.rate(), s.here(), s.time_format())) else { return };
    if with(|s| s.need_doc()) != Some(true) {
        return;
    }
    let in_samples = fmt == time::TimeFormat::Samples;
    let form = Form::new(&f, "Go To");
    let units = form.choice("Positions in", &["Time", "Samples"], in_samples as usize);
    let t = form.text("Position", &format_position(here, rate, in_samples));
    // Switching units rewrites what's typed in the new units.
    let samples = std::rc::Rc::new(std::cell::Cell::new(in_samples));
    {
        let samples = samples.clone();
        units.on_selection_changed(move |_| {
            let now = units.get_selection() == Some(1);
            let was = samples.replace(now);
            if now != was
                && let Some(fr) = parse_position(&t.get_value(), rate, was)
            {
                t.set_value(&format_position(fr, rate, now));
            }
        });
    }
    form.finish_layout(&[]);
    t.set_focus();
    loop {
        if !form.show() {
            return;
        }
        let s = samples.get();
        match parse_position(&t.get_value(), rate, s) {
            Some(fr) => {
                with(|s| s.move_to(fr));
                return;
            }
            None => {
                let msg = if s { "Enter a sample number like 44100" } else { "Enter a time like 1:23.5" };
                invalid(msg, &t);
            }
        }
    }
}

pub fn insert_silence() {
    let Some((f, rate)) = with(|s| (s.frame, s.rate())) else { return };
    if with(|s| s.need_doc()) != Some(true) {
        return;
    }
    let form = Form::new(&f, "Insert Silence");
    let t = form.text("Length", "1s");
    form.finish_layout(&[]);
    loop {
        if !form.show() {
            return;
        }
        match parse_time(&t.get_value(), rate) {
            Some(fr) if fr > 0 => {
                with(|s| {
                    s.stop_for_edit();
                    s.doc.as_mut().unwrap().insert_silence(fr);
                    let m = format!("Inserted {} of silence", s.fmt(fr));
                    s.edited(&m);
                });
                return;
            }
            _ => invalid("Enter a length like 2s or 500ms", &t),
        }
    }
}

/// Edit > Channels > Select Channels (GoldWave's Channel Selector): a
/// checkbox per channel, plus All (and Left / Right for surround sounds,
/// which pick every left or right channel).
pub fn select_channels() {
    let Some((f, info)) = with(|s| (s.frame, s.doc.as_ref().map(|d| (d.channels(), d.channel_mask())))) else {
        return;
    };
    let Some((n, mask)) = info else {
        with(|s| s.say("No sound open"));
        return;
    };
    if n < 2 {
        with(|s| s.say("This sound is mono"));
        return;
    }
    let form = Form::new(&f, "Select Channels");
    let boxes: Vec<CheckBox> = (0..n.min(64))
        .map(|c| {
            let name = fastedit_core::channel_name(c, n);
            let label = if n == 2 { name } else { format!("Channel {}", c + 1) };
            form.checkbox(&label, mask.contains(c))
        })
        .collect();
    let all_btn = Button::builder(&form.dlg).with_label("&All").build();
    let mut extra = vec![all_btn];
    let set = {
        let boxes = boxes.clone();
        move |pick: &dyn Fn(usize) -> bool| {
            for (c, b) in boxes.iter().enumerate() {
                b.set_value(pick(c));
            }
        }
    };
    {
        let set = set.clone();
        all_btn.on_click(move |_| set(&|_| true));
    }
    if n > 2 {
        // GoldWave: "Left selects all left channels", "Right all right".
        let left = Button::builder(&form.dlg).with_label("&Left Channels").build();
        let right = Button::builder(&form.dlg).with_label("&Right Channels").build();
        {
            let set = set.clone();
            left.on_click(move |_| set(&|c| c % 2 == 0));
        }
        right.on_click(move |_| set(&|c| c % 2 == 1));
        extra.push(left);
        extra.push(right);
    }
    form.finish_layout(&extra);
    if let Some(b) = boxes.first() {
        b.set_focus();
    }
    loop {
        if !form.show() {
            return;
        }
        let flags: Vec<bool> = boxes.iter().map(CheckBox::is_checked).collect();
        if !flags.contains(&true) {
            invalid("Select at least one channel", &boxes[0]);
            continue;
        }
        with(|s| s.set_channel_mask(fastedit_core::ChannelMask::from_flags(&flags)));
        return;
    }
}

/// The Mix dialog's settings, remembered between uses.
#[derive(Clone, Copy)]
struct MixSettings {
    at_start_marker: bool,
    offset_secs: f64,
    volume_db: f64,
    /// The original audio's volume under the mix.
    original_db: f64,
    /// Lower the original where the clipboard is louder than the threshold.
    duck: bool,
    duck_threshold_db: f64,
    duck_by_db: f64,
    invert: bool,
    fit: bool,
}

thread_local! {
    static LAST_MIX: std::cell::Cell<MixSettings> = const {
        std::cell::Cell::new(MixSettings {
            at_start_marker: false,
            offset_secs: 0.0,
            volume_db: 0.0,
            original_db: 0.0,
            duck: false,
            duck_threshold_db: -30.0,
            duck_by_db: 12.0,
            invert: false,
            fit: false,
        })
    };
}

/// Edit > Mix (Ctrl+M): mix the clipboard into the sound, GoldWave style:
/// where it starts (cursor or start marker, plus an offset), its volume and
/// the original audio's volume under it, invert, and trim/loop to fit the
/// selection. F4 previews the mixed part.
pub fn mix() {
    let Some(Some((f, rate, has_sel))) = with(|s| {
        if !s.need_doc() {
            return None;
        }
        if s.clipboard.is_none() {
            s.say("Clipboard is empty");
            return None;
        }
        s.stop_for_edit();
        let d = s.doc.as_ref().unwrap();
        Some((s.frame, d.rate(), !d.selection().is_empty()))
    }) else {
        return;
    };
    let last = LAST_MIX.with(|l| l.get());
    let form = Form::new(&f, "Mix");
    let at = form.choice("Mix at", &["Cursor", "Start marker"], last.at_start_marker as usize);
    let offset =
        form.number_limited("Time where mix will begin, after that point (s)", 0.0, 600.0, (0.0, 86_400.0), last.offset_secs, 0.1, 3);
    let volume = form.number_limited("Clipboard volume (dB)", -60.0, 12.0, (-120.0, 24.0), last.volume_db, 0.5, 1);
    let original =
        form.number_limited("Original audio volume (dB)", -60.0, 12.0, (-120.0, 24.0), last.original_db, 0.5, 1);
    let duck = form.checkbox("Duck the original audio while the clipboard plays", last.duck);
    let duck_threshold = form.number_limited(
        "Duck when the clipboard is louder than (dB)",
        -60.0,
        0.0,
        (-120.0, 0.0),
        last.duck_threshold_db,
        1.0,
        1,
    );
    let duck_by = form.number_limited("Duck by (dB)", 0.0, 60.0, (0.0, 120.0), last.duck_by_db, 1.0, 1);
    let invert = form.checkbox("Invert the clipboard", last.invert);
    let fit = has_sel.then(|| form.checkbox("Trim or loop the clipboard to fit the selection", last.fit));
    let preview_btn = Button::builder(&form.dlg).with_label("&Preview (F4)").build();
    let stop_btn = Button::builder(&form.dlg).with_label("S&top (F8)").build();
    form.finish_layout(&[preview_btn, stop_btn]);

    let read = {
        let (offset, volume, original) = (offset.clone(), volume.clone(), original.clone());
        let (duck_threshold, duck_by) = (duck_threshold.clone(), duck_by.clone());
        move || MixSettings {
            at_start_marker: at.get_selection() == Some(1),
            offset_secs: offset.value(),
            volume_db: volume.value(),
            original_db: original.value(),
            duck: duck.is_checked(),
            duck_threshold_db: duck_threshold.value(),
            duck_by_db: duck_by.value(),
            invert: invert.is_checked(),
            fit: fit.is_some_and(|c| c.is_checked()),
        }
    };
    // The document range and mix options these settings mean.
    let options = move |m: MixSettings, d: &Document| {
        let sel = d.selection();
        let base = if m.at_start_marker { sel.start } else { d.cursor() };
        let off = (m.offset_secs * rate as f64).round() as usize;
        let at = (base + off).min(d.len());
        let gain = fastedit_dsp::db_to_gain(m.volume_db as f32) * if m.invert { -1.0 } else { 1.0 };
        // Fit to the rest of the selection after the start point.
        let fit_len = (m.fit && !sel.is_empty()).then(|| sel.end.saturating_sub(at)).filter(|n| *n > 0);
        let original_gain = fastedit_dsp::db_to_gain(m.original_db as f32);
        let duck = m.duck.then(|| fastedit_core::Duck {
            threshold: fastedit_dsp::db_to_gain(m.duck_threshold_db as f32),
            depth: fastedit_dsp::db_to_gain(-m.duck_by_db as f32),
        });
        fastedit_core::MixOptions { at, gain, original_gain, duck, fit_len }
    };

    let preview = {
        let read = read.clone();
        move || {
            with(|s| {
                let (Some(d), Some(clip)) = (s.doc.as_ref(), s.clipboard.as_ref()) else { return };
                let (_, mixed) = d.mix_result(clip, options(read(), d));
                let len = mixed.len();
                match s.engine.as_mut() {
                    Some(en) if len > 0 => {
                        en.stop();
                        en.set_processor(None);
                        en.set_source(std::sync::Arc::new(mixed));
                        en.play(0, 0..len, true);
                    }
                    Some(_) => {}
                    None => s.say("No audio output device"),
                }
            });
        }
    };
    let stop = || {
        with(|s| {
            if let Some(en) = s.engine.as_mut() {
                en.stop();
            }
        });
    };
    {
        let p = preview.clone();
        preview_btn.on_click(move |_| p());
    }
    stop_btn.on_click(move |_| stop());
    {
        let p = preview.clone();
        form.dlg.on_char_hook(move |e: WindowEventData| {
            let mut handled = false;
            if let WindowEventData::Keyboard(k) = &e {
                if !k.control_down() && !k.alt_down() {
                    match k.get_key_code().unwrap_or(0) {
                        WXK_F4 => {
                            p();
                            handled = true;
                        }
                        WXK_F8 => {
                            stop();
                            handled = true;
                        }
                        _ => {}
                    }
                }
            }
            e.skip(!handled);
        });
    }

    at.set_focus();
    let ok = form.show();
    let m = read();
    // The preview swapped the engine's source; give it the sound back.
    with(|s| {
        if let Some(en) = s.engine.as_mut() {
            en.stop();
        }
        s.sync_engine();
    });
    if !ok {
        with(|s| s.say("Cancelled"));
        return;
    }
    LAST_MIX.with(|l| l.set(m));
    with(|s| {
        let Some(clip) = s.clipboard.clone() else { return };
        let d = s.doc.as_mut().unwrap();
        let opts = options(m, d);
        d.mix("Mix", &clip, opts);
        let len = s.doc.as_ref().unwrap().selection().len();
        let msg = format!("Mixed {}", s.fmt(len));
        s.edited(&msg);
    });
}

/// Notes after the generated shortcut list in the keyboard help.
const KEYS_NOTES: &str = "\
Notes
Play buttons 1 to 3 do whatever you choose for them in Settings.
Hold the rewind and fast forward keys to scan; release to stop scanning.
Stop passes the key through when nothing is playing.
Change any shortcut in Options, Keyboard Shortcuts.

Effect and generator dialogs
F4  Preview (loops, follows changes live)
F8  Stop preview
Enter  Apply.  Escape  Cancel

Number fields
Up and Down arrows  One step.  Page Up and Page Down  Ten steps
Control+Up and Control+Down  A tenth of a step
Control+Home and Control+End  Bottom and top of the normal range
Type a value beyond the normal range for more extreme settings

Effects apply to the selection, or to the whole sound when nothing is selected.
";

/// The keyboard help text, generated from the current keymap.
fn keys_text() -> String {
    let map = with(|s| s.keymap.clone()).unwrap_or_else(|| crate::keymap::Keymap::preset("goldwave"));
    let mut out = String::from("FastEdit keyboard commands\n");
    let mut category = "";
    for c in crate::keymap::commands() {
        let keys = map.keys(&c.id);
        if keys.is_empty() {
            continue;
        }
        if c.category != category {
            category = c.category;
            out.push_str(&format!("\n{category}\n"));
        }
        let spoken: Vec<String> = keys.iter().map(|k| k.spoken()).collect();
        out.push_str(&format!("{}: {}\n", c.name, spoken.join(", ")));
    }
    out.push('\n');
    out.push_str(KEYS_NOTES);
    out
}

pub fn keys_help() {
    let Some(f) = frame() else { return };
    let dlg = Dialog::builder(&f, "Keyboard Commands")
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .build();
    let text = TextCtrl::builder(&dlg)
        .with_value(&keys_text().replace('\n', "\r\n"))
        .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly)
        .with_size(Size::new(560, 420))
        .build();
    text.set_accessibility_label("Keyboard commands");
    let close = Button::builder(&dlg).with_id(ID_CANCEL).with_label("Close").build();
    let root = BoxSizer::builder(Orientation::Vertical).build();
    root.add(&text, 1, SizerFlag::Expand | SizerFlag::All, 8);
    root.add(&close, 0, SizerFlag::AlignRight | SizerFlag::Right | SizerFlag::Bottom, 8);
    dlg.set_sizer_and_fit(root, true);
    text.set_insertion_point(0);
    text.set_focus();
    dlg.show_modal();
    dlg.destroy();
}

pub fn about() {
    let Some((f, backend, device)) = with(|s| {
        (
            s.frame,
            s.speech.backend_name(),
            s.engine.as_ref().map(|e| format!("{} at {} hertz", e.device_name, e.device_rate)),
        )
    }) else {
        return;
    };
    let msg = format!(
        "FastEdit {}\nA fast, blind-first audio editor.\n\nSpeech: {backend} (via Prism)\nAudio output: {}",
        env!("CARGO_PKG_VERSION"),
        device.unwrap_or_else(|| "none".into())
    );
    MessageDialog::builder(&f, &msg, "About FastEdit")
        .with_style(MessageDialogStyle::OK | MessageDialogStyle::IconInformation)
        .build()
        .show_modal();
}

#[cfg(test)]
mod tests {
    use super::{format_position, parse_position};

    #[test]
    fn marker_positions_in_time_or_samples() {
        // Samples mode: plain numbers are samples.
        assert_eq!(parse_position("44100", 44100, true), Some(44100));
        assert_eq!(format_position(44100, 44100, true), "44100");
        // Time mode: a plain number is seconds.
        assert_eq!(parse_position("2", 44100, false), Some(88200));
        assert_eq!(format_position(66150, 44100, false), "0:01.500");
        // Either mode takes the other forms too.
        assert_eq!(parse_position("1.5s", 44100, true), Some(66150));
        assert_eq!(parse_position("300 samples", 44100, false), Some(300));
        assert_eq!(parse_position("banana", 44100, true), None);
        // Switching units round-trips.
        let fr = parse_position(&format_position(12345, 48000, true), 48000, true).unwrap();
        assert_eq!(fr, 12345);
    }
}