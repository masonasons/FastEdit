//! Long jobs (open, save, apply an effect, generate) run on a worker thread.
//! If one takes longer than a moment, a progress dialog appears: a status
//! line, a progress bar, Pause/Resume and Cancel (Escape cancels too).
//!
//! The worker gets a [`Progress`] handle; the core and DSP crates report
//! progress through it and stop when it's cancelled.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastedit_core::Progress;
use wxdragon::prelude::*;

use crate::state::with;

/// Jobs that finish within this time never show the dialog.
const QUIET_FOR: Duration = Duration::from_millis(250);

/// Run `task` on a worker thread, showing a progress dialog titled `title`
/// if it takes a while. Returns the task's result; the task sees
/// cancellation through the `Progress` it's given.
pub fn run<R, F>(title: &str, task: F) -> R
where
    R: Send + 'static,
    F: FnOnce(&Progress) -> R + Send + 'static,
{
    let progress = Progress::new();
    let slot: Arc<Mutex<Option<R>>> = Arc::new(Mutex::new(None));
    let worker = {
        let (progress, slot) = (progress.clone(), slot.clone());
        std::thread::spawn(move || {
            let r = task(&progress);
            *slot.lock().unwrap() = Some(r);
        })
    };
    let done: std::rc::Rc<dyn Fn() -> bool> = {
        let slot = slot.clone();
        std::rc::Rc::new(move || slot.lock().map(|s| s.is_some()).unwrap_or(true))
    };

    // Most jobs finish quickly: don't flash a dialog for them.
    let started = Instant::now();
    while !done() && started.elapsed() < QUIET_FOR {
        std::thread::sleep(Duration::from_millis(5));
    }
    if !done() {
        show_dialog(title, &progress, done);
    }
    let _ = worker.join();
    let r = slot.lock().unwrap().take();
    r.expect("progress task produced no result")
}

fn show_dialog(title: &str, progress: &Progress, done: std::rc::Rc<dyn Fn() -> bool>) {
    let Some(frame) = with(|s| s.frame) else {
        // No main window (shouldn't happen): just wait.
        while !done() {
            std::thread::sleep(Duration::from_millis(20));
        }
        return;
    };
    let dlg = Dialog::builder(&frame, title).with_style(DialogStyle::Caption | DialogStyle::SystemMenu).build();
    let root = BoxSizer::builder(Orientation::Vertical).build();
    let status = StaticText::builder(&dlg).with_label(&format!("{title}...")).build();
    root.add(&status, 0, SizerFlag::Expand | SizerFlag::All, 10);
    let gauge = Gauge::builder(&dlg).with_range(1000).with_size(Size::new(360, 20)).build();
    gauge.set_accessibility_label(title);
    root.add(&gauge, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    row.add_stretch_spacer(1);
    let pause = Button::builder(&dlg).with_label("&Pause").build();
    let cancel = Button::builder(&dlg).with_id(ID_CANCEL).with_label("Cancel").build();
    row.add(&pause, 0, SizerFlag::All, 4);
    row.add(&cancel, 0, SizerFlag::All, 4);
    root.add_sizer(&row, 0, SizerFlag::Expand | SizerFlag::All, 6);
    dlg.set_sizer_and_fit(root, true);
    dlg.centre();

    {
        let p = progress.clone();
        pause.on_click(move |_| {
            let paused = !p.is_paused();
            p.set_paused(paused);
            pause.set_label(if paused { "&Resume" } else { "&Pause" });
        });
    }
    {
        let p = progress.clone();
        cancel.on_click(move |_| {
            p.set_paused(false);
            p.cancel();
            status.set_label("Cancelling...");
        });
    }
    // Escape or closing the window also cancels; the dialog closes once the
    // worker has stopped.
    {
        let p = progress.clone();
        dlg.on_close(move |e: WindowEventData| {
            p.set_paused(false);
            p.cancel();
            if let WindowEventData::General(ev) = &e {
                ev.veto();
            }
        });
    }

    let timer = Timer::new(&dlg);
    {
        let p = progress.clone();
        let last_text = std::cell::RefCell::new(String::new());
        timer.on_tick(move |_| {
            if done() {
                dlg.end_modal(ID_OK);
                return;
            }
            if let Some(f) = p.fraction() {
                gauge.set_value((f * 1000.0) as i32);
            }
            let text = if p.is_cancelled() {
                "Cancelling...".to_string()
            } else {
                let stage = p.stage();
                let stage = if stage.is_empty() { "Working".to_string() } else { stage };
                let pct = p.fraction().map(|f| format!(", {:.0}%", f * 100.0)).unwrap_or_default();
                let paused = if p.is_paused() { ", paused" } else { "" };
                format!("{stage}{pct}{paused}")
            };
            if *last_text.borrow() != text {
                status.set_label(&text);
                *last_text.borrow_mut() = text;
            }
        });
    }
    timer.start(100, false);
    cancel.set_focus();
    dlg.show_modal();
    timer.stop();
    dlg.destroy();
}
