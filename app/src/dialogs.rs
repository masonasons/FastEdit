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
}

impl Form {
    pub fn new(parent: &dyn WxWidget, title: &str) -> Self {
        let dlg = Dialog::builder(parent, title).with_style(DialogStyle::DefaultDialogStyle).build();
        let grid = FlexGridSizer::builder(0, 2).with_gap(Size::new(8, 8)).build();
        grid.add_growable_col(1, 1);
        let root = BoxSizer::builder(Orientation::Vertical).build();
        Form { dlg, grid, root }
    }

    fn label(&self, text: &str) {
        let l = StaticText::builder(&self.dlg).with_label(&format!("{text}:")).build();
        self.grid.add(&l, 0, SizerFlag::AlignCenterVertical, 0);
    }

    pub fn text(&self, label: &str, value: &str) -> TextCtrl {
        self.label(label);
        let t = TextCtrl::builder(&self.dlg).with_value(value).build();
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
        self.label(label);
        let n = NumberField::new(&self.dlg, label, min, max, value, step, digits);
        self.grid.add(&n.text, 1, SizerFlag::Expand, 0);
        n
    }

    pub fn checkbox(&self, label: &str, value: bool) -> CheckBox {
        // Checkboxes carry their own label; keep the two-column grid aligned.
        self.grid.add_spacer(0);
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

pub fn new_sound() {
    if !crate::state::confirm_discard() {
        return;
    }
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
                    s.set_doc(doc);
                    s.say("New sound");
                });
                return;
            }
            None => invalid("Length is not a valid time", &len),
        }
    }
}

pub fn set_markers() {
    let Some((f, rate, sel)) = with(|s| (s.frame, s.rate(), s.doc.as_ref().map(|d| d.selection()))) else { return };
    let Some(sel) = sel else {
        with(|s| s.say("No sound open"));
        return;
    };
    let clock = |fr: usize| time::format_clock(fr as f64 / rate as f64);
    let form = Form::new(&f, "Set Markers");
    let start = form.text("Start", &clock(sel.start));
    let end = form.text("Finish", &clock(sel.end));
    form.finish_layout(&[]);
    loop {
        if !form.show() {
            return;
        }
        let (Some(a), Some(b)) = (parse_time(&start.get_value(), rate), parse_time(&end.get_value(), rate)) else {
            invalid("Enter times like 1:23.5, 83.5s or 500ms", &start);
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

pub fn go_to() {
    let Some((f, rate, here)) = with(|s| (s.frame, s.rate(), s.here())) else { return };
    if with(|s| s.need_doc()) != Some(true) {
        return;
    }
    let form = Form::new(&f, "Go To");
    let t = form.text("Time", &time::format_clock(here as f64 / rate as f64));
    form.finish_layout(&[]);
    loop {
        if !form.show() {
            return;
        }
        match parse_time(&t.get_value(), rate) {
            Some(fr) => {
                with(|s| s.move_to(fr));
                return;
            }
            None => invalid("Enter a time like 1:23.5", &t),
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

const KEYS: &str = "\
FastEdit keyboard commands

Playback
F2, F3, F4  Play buttons 1 to 3. By default: selection, from cursor, whole sound.
    Choose what each one does in Settings (Control+Comma).
Space  Pause or resume; when stopped, play from the cursor
J, K, L  Hold J to rewind, K plays at normal speed, hold L to fast forward
F5  Rewind: hold to scan backwards
F6  Fast forward: hold to scan forwards
F7  Pause or resume
F8 or Escape  Stop; by default the cursor moves to where playback stopped

Settings
Control+Comma  Settings: play keys, audio device, speech, editing.
    Control+Tab moves between the pages.

Moving
Left and Right arrows  Move by the zoom step (seeks while playing)
Up arrow  Zoom in (smaller steps)
Down arrow  Zoom out (larger steps)
Home and End  Start and end of the sound
Control+Left and Control+Right  Go to start or finish marker
Control+G  Go to a typed time

Selecting
Left bracket  Set start marker at the cursor, or at the playback position while playing
Right bracket  Set finish marker
Shift+Left and Shift+Right  Move the start marker by the zoom step
Control+Shift+Left and Control+Shift+Right  Move the finish marker by the zoom step
Control+K  Type exact marker times
Control+A  Select all
Control+Shift+A  Select none

Information
1  Position
2  Start marker
3  Finish marker
4  Selection length
5  Sound information
6  Peak level of the selection

Editing
Control+Z and Control+Y  Undo and redo
Control+X, C, V  Cut, copy, paste at cursor
Control+M  Mix clipboard in at the cursor
Delete  Delete selection
Control+T  Trim to selection
Control+Shift+I  Insert silence

Effect dialogs
F4  Preview the effect on the selection (loops, follows changes live)
F8  Stop preview
Enter  Apply.  Escape  Cancel

Effects apply to the selection, or to the whole sound when nothing is selected.
";

pub fn keys_help() {
    let Some(f) = frame() else { return };
    let dlg = Dialog::builder(&f, "Keyboard Commands")
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .build();
    let text = TextCtrl::builder(&dlg)
        .with_value(&KEYS.replace('\n', "\r\n"))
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
