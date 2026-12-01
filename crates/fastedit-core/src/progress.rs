//! Progress, pause and cancel for long operations (loading, saving, applying
//! effects).
//!
//! The UI thread makes a [`Progress`], hands a clone to the worker thread and
//! watches it: [`fraction`](Progress::fraction) and [`stage`](Progress::stage)
//! for display, [`set_paused`](Progress::set_paused) and
//! [`cancel`](Progress::cancel) for the Pause and Cancel buttons. The worker
//! sets a total, reports work done against it and calls
//! [`check`](Progress::check) regularly (every few tens of milliseconds of
//! work at most), which returns [`Cancelled`] once cancelled and waits while
//! paused.
//!
//! The total and the work done are in whatever unit the operation likes
//! (frames, bytes); only their ratio is shown. A total of 0 means unknown.
//! [`Progress::none`] is a handle nobody watches: every call on it is a
//! no-op and `check` always succeeds, so the plain (non-`_with`) functions
//! cost nothing extra.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long [`Progress::check`] sleeps between looks while paused.
const PAUSE_POLL: Duration = Duration::from_millis(30);

/// The operation was cancelled through its [`Progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cancelled")
    }
}

impl std::error::Error for Cancelled {}

#[derive(Debug, Default)]
struct Inner {
    /// 0 while unknown.
    total: AtomicU64,
    done: AtomicU64,
    paused: AtomicBool,
    cancelled: AtomicBool,
    stage: Mutex<String>,
}

/// A shareable progress, pause and cancel handle. Cloning it is cheap and
/// every clone refers to the same state.
#[derive(Debug, Clone)]
pub struct Progress(Option<Arc<Inner>>);

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

impl Progress {
    /// A fresh handle: nothing done, total unknown, running.
    pub fn new() -> Self {
        Progress(Some(Arc::new(Inner::default())))
    }

    /// A handle nobody watches: updates are ignored, it never pauses or
    /// cancels.
    pub const fn none() -> Self {
        Progress(None)
    }

    // ------------------------------------------------------------ UI side

    /// Pause or resume. A paused worker waits in its next [`check`](Self::check).
    pub fn set_paused(&self, paused: bool) {
        if let Some(i) = &self.0 {
            i.paused.store(paused, Ordering::Relaxed);
        }
    }

    pub fn is_paused(&self) -> bool {
        self.0.as_ref().is_some_and(|i| i.paused.load(Ordering::Relaxed))
    }

    /// Ask the worker to stop. Its next [`check`](Self::check) (including one
    /// waiting while paused) returns [`Cancelled`]. Cannot be undone.
    pub fn cancel(&self) {
        if let Some(i) = &self.0 {
            i.cancelled.store(true, Ordering::Relaxed);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.as_ref().is_some_and(|i| i.cancelled.load(Ordering::Relaxed))
    }

    /// How far along, 0 to 1; `None` while the total is unknown.
    pub fn fraction(&self) -> Option<f64> {
        let total = self.total()?;
        Some((self.done() as f64 / total as f64).min(1.0))
    }

    /// What's happening now ("Decoding", "Stretching"...); empty if not set.
    pub fn stage(&self) -> String {
        match &self.0 {
            Some(i) => i.stage.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            None => String::new(),
        }
    }

    /// The total, or `None` while unknown.
    pub fn total(&self) -> Option<u64> {
        self.0.as_ref().map(|i| i.total.load(Ordering::Relaxed)).filter(|&t| t > 0)
    }

    /// Work done so far, in the total's unit.
    pub fn done(&self) -> u64 {
        self.0.as_ref().map_or(0, |i| i.done.load(Ordering::Relaxed))
    }

    // -------------------------------------------------------- worker side

    pub fn set_stage(&self, stage: &str) {
        if let Some(i) = &self.0 {
            let mut s = i.stage.lock().unwrap_or_else(|e| e.into_inner());
            if *s != stage {
                s.clear();
                s.push_str(stage);
            }
        }
    }

    /// Set the total amount of work (0 = unknown).
    pub fn set_total(&self, total: u64) {
        if let Some(i) = &self.0 {
            i.total.store(total, Ordering::Relaxed);
        }
    }

    pub fn set_done(&self, done: u64) {
        if let Some(i) = &self.0 {
            i.done.store(done, Ordering::Relaxed);
        }
    }

    /// Add to the work done. Safe to call from several threads at once.
    pub fn add_done(&self, n: u64) {
        if let Some(i) = &self.0 {
            i.done.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// [`add_done`](Self::add_done) then [`check`](Self::check).
    pub fn advance(&self, n: u64) -> Result<(), Cancelled> {
        self.add_done(n);
        self.check()
    }

    /// Mark the operation complete: done = total (both 1 if the total was
    /// never known), so the fraction is exactly 1.
    pub fn finish(&self) {
        if let Some(i) = &self.0 {
            let total = i.total.load(Ordering::Relaxed);
            if total == 0 {
                i.total.store(1, Ordering::Relaxed);
                i.done.store(1, Ordering::Relaxed);
            } else {
                i.done.store(total, Ordering::Relaxed);
            }
        }
    }

    /// `Err(Cancelled)` once cancelled. While paused, waits (sleeping about
    /// 30 ms at a time) until resumed or cancelled.
    pub fn check(&self) -> Result<(), Cancelled> {
        let Some(i) = &self.0 else { return Ok(()) };
        loop {
            if i.cancelled.load(Ordering::Relaxed) {
                return Err(Cancelled);
            }
            if !i.paused.load(Ordering::Relaxed) {
                return Ok(());
            }
            std::thread::sleep(PAUSE_POLL);
        }
    }
}

/// Helpers for testing operations that take a [`Progress`].
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::time::Instant;

    /// Run `work` while another thread samples `p` every 100 µs, panicking
    /// if the work done is ever past a known total. Returns `work`'s result
    /// and how many samples were strictly between 0 and 1.
    pub(crate) fn watched<T: Send>(p: &Progress, work: impl FnOnce() -> T + Send) -> (T, usize) {
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let sampler = s.spawn(|| {
                let mut between = 0;
                while !stop.load(Ordering::Relaxed) {
                    // Totals may change between phases: only a done count
                    // past the total read both before and after is wrong.
                    let (t1, d, t2) = (p.total(), p.done(), p.total());
                    if let (Some(t1), Some(t2)) = (t1, t2) {
                        assert!(d <= t1 || d <= t2, "done {d} past total {t1}/{t2} ({})", p.stage());
                    }
                    if p.fraction().is_some_and(|f| f > 0.0 && f < 1.0) {
                        between += 1;
                    }
                    std::thread::sleep(Duration::from_micros(100));
                }
                between
            });
            let r = work();
            stop.store(true, Ordering::Relaxed);
            (r, sampler.join().unwrap())
        })
    }

    /// Spin until `cond` holds; panics after 60 s.
    pub(crate) fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let t = Instant::now();
        while !cond() {
            assert!(t.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
            std::thread::yield_now();
        }
    }

    /// The progress is complete: a known total, all of it done.
    pub(crate) fn assert_complete(p: &Progress, what: &str) {
        let total = p.total().unwrap_or_else(|| panic!("{what}: total unknown at the end"));
        assert_eq!(p.done(), total, "{what}");
        assert_eq!(p.fraction(), Some(1.0), "{what}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn none_ignores_everything() {
        let p = Progress::none();
        p.set_total(10);
        p.add_done(5);
        p.set_stage("Working");
        p.set_paused(true);
        p.cancel();
        assert_eq!(p.fraction(), None);
        assert_eq!(p.stage(), "");
        assert!(!p.is_paused() && !p.is_cancelled());
        assert_eq!(p.check(), Ok(()));
        assert_eq!(p.advance(3), Ok(()));
    }

    #[test]
    fn fraction_and_stage() {
        let p = Progress::new();
        assert_eq!(p.fraction(), None);
        p.set_total(200);
        assert_eq!(p.fraction(), Some(0.0));
        p.add_done(50);
        let q = p.clone();
        q.add_done(50);
        assert_eq!(p.fraction(), Some(0.5));
        p.set_done(500);
        assert_eq!(p.fraction(), Some(1.0), "clamped");
        p.set_stage("Encoding");
        assert_eq!(q.stage(), "Encoding");
        let u = Progress::new();
        u.add_done(7);
        u.finish();
        assert_eq!(u.fraction(), Some(1.0));
        assert_eq!(Cancelled.to_string(), "Cancelled");
    }

    #[test]
    fn cancel_stops_check_even_while_paused() {
        let p = Progress::new();
        p.set_paused(true);
        let q = p.clone();
        let t = Instant::now();
        let worker = std::thread::spawn(move || q.check());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!worker.is_finished(), "check returned while paused");
        p.cancel();
        assert_eq!(worker.join().unwrap(), Err(Cancelled));
        assert!(t.elapsed() < Duration::from_secs(1));
        assert!(p.is_cancelled());
    }

    /// A worker doing 1 ms steps stops advancing while paused and finishes
    /// once resumed.
    #[test]
    fn pause_and_resume() {
        let p = Progress::new();
        p.set_total(300);
        let q = p.clone();
        let worker = std::thread::spawn(move || -> Result<(), Cancelled> {
            for _ in 0..300 {
                std::thread::sleep(Duration::from_millis(1));
                q.advance(1)?;
            }
            Ok(())
        });
        while p.done() < 20 {
            std::thread::sleep(Duration::from_millis(1));
        }
        p.set_paused(true);
        assert!(p.is_paused());
        std::thread::sleep(Duration::from_millis(80));
        let held = p.done();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(p.done(), held, "advanced while paused");
        assert!(held < 300);
        p.set_paused(false);
        assert_eq!(worker.join().unwrap(), Ok(()));
        assert_eq!(p.fraction(), Some(1.0));
    }
}
