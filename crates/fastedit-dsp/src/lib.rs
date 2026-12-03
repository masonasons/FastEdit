//! FastEdit effects.
//!
//! Every effect is a [`Processor`] that works in place on planar blocks, so
//! the same code serves realtime preview (on the audio thread, with live
//! parameter changes) and offline rendering. Processors must not allocate,
//! lock or block in `process`/`set_params`.

mod biquad;
mod doppler;
mod effects;
/// Ports of FastPlay's effects (C:\stuff\fastplay\src).
mod fastplay;
mod generators;
mod render;
/// Time and Pitch: resampling, Sonic (FastPlay's Speedy/Sonic, ported) and
/// Signalsmith Stretch (FastPlay's, through a C++ shim).
mod timepitch;

pub use effects::registry;
pub use fastedit_core::{Cancelled, Progress};
pub use generators::{DTMF_PAUSE_SECS, DtmfError, dtmf, dtmf_frames, dtmf_pair, generate, generate_with, generators};
pub use render::{Rendered, apply, apply_processor, apply_with, prepare_ctx};
pub use timepitch::resample_to;

/// What kind of control a parameter gets in its dialog.
#[derive(Debug, Clone, Copy)]
pub enum ParamKind {
    /// Numeric value edited with a spin/edit control.
    Number { min: f32, max: f32, step: f32, digits: u32 },
    /// One of a fixed set of options; value is the index.
    Choice(&'static [&'static str]),
    /// Checkbox; value is 0 or 1.
    Toggle,
}

#[derive(Debug, Clone, Copy)]
pub struct ParamSpec {
    pub id: &'static str,
    /// Label as it should be read and shown, without the unit.
    pub name: &'static str,
    /// Unit appended for display and speech ("dB", "Hz", "ms", "%").
    pub unit: &'static str,
    pub kind: ParamKind,
    pub default: f32,
    /// Hard limits for numbers. `ParamKind::Number`'s min/max is the normal
    /// range (arrow keys stop at its ends); a value typed in may go as far
    /// as these, for more extreme results. Processors must stay finite and
    /// in bounds anywhere within them.
    pub limit_min: f32,
    pub limit_max: f32,
    /// When to show this control, given all current values (in `params()`
    /// order). `None` = always. Hidden controls are skipped by Tab, so a
    /// dialog only offers settings that apply (e.g. Semitones only in Rate
    /// mode). Hidden params still pass their value to the effect.
    pub visible: Option<fn(&[f32]) -> bool>,
}

impl ParamSpec {
    pub const fn number(
        id: &'static str,
        name: &'static str,
        unit: &'static str,
        min: f32,
        max: f32,
        default: f32,
        step: f32,
        digits: u32,
    ) -> Self {
        Self {
            id,
            name,
            unit,
            kind: ParamKind::Number { min, max, step, digits },
            default,
            limit_min: min,
            limit_max: max,
            visible: None,
        }
    }
    /// Show this control only when `f(values)` is true.
    pub const fn shown_when(mut self, f: fn(&[f32]) -> bool) -> Self {
        self.visible = Some(f);
        self
    }
    /// Allow typed values beyond the normal range, up to these hard limits.
    pub const fn limits(mut self, lo: f32, hi: f32) -> Self {
        self.limit_min = lo;
        self.limit_max = hi;
        self
    }
    pub const fn choice(id: &'static str, name: &'static str, options: &'static [&'static str], default: usize) -> Self {
        Self {
            id,
            name,
            unit: "",
            kind: ParamKind::Choice(options),
            default: default as f32,
            limit_min: 0.0,
            limit_max: 0.0,
            visible: None,
        }
    }
    pub const fn toggle(id: &'static str, name: &'static str, default: bool) -> Self {
        Self {
            id,
            name,
            unit: "",
            kind: ParamKind::Toggle,
            default: if default { 1.0 } else { 0.0 },
            limit_min: 0.0,
            limit_max: 1.0,
            visible: None,
        }
    }

    /// Clamp to the hard limits (not the normal range).
    pub fn clamp(&self, v: f32) -> f32 {
        let v = if v.is_finite() { v } else { self.default };
        match self.kind {
            ParamKind::Number { .. } => v.clamp(self.limit_min, self.limit_max),
            ParamKind::Choice(o) => v.round().clamp(0.0, (o.len() - 1) as f32),
            ParamKind::Toggle => {
                if v >= 0.5 {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    Volume,
    Filter,
    Dynamics,
    Delay,
    Modulation,
    Distortion,
    Channel,
    Special,
    /// Generators (Tools menu): they write a signal rather than change one.
    Generate,
}

impl Category {
    pub const ALL: [Category; 8] = [
        Category::Volume,
        Category::Filter,
        Category::Dynamics,
        Category::Delay,
        Category::Modulation,
        Category::Distortion,
        Category::Channel,
        Category::Special,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Category::Volume => "&Volume",
            Category::Filter => "&Filter",
            Category::Dynamics => "&Dynamics",
            Category::Delay => "&Echo and Reverb",
            Category::Modulation => "&Modulation",
            Category::Distortion => "Dis&tortion",
            Category::Channel => "&Channels",
            Category::Special => "&Special",
            Category::Generate => "&Generate",
        }
    }
}

/// Information about the material being processed, available when a
/// processor is created.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub rate: f32,
    pub channels: usize,
    /// Length of the range being processed, in frames.
    pub range_len: u64,
    /// Peak absolute level per channel over the range (pre-analysed).
    pub peak: Vec<f32>,
}

pub trait Processor: Send {
    /// Update parameters (values in [`Effect::params`] order). Realtime-safe.
    fn set_params(&mut self, params: &[f32]);
    /// Clear internal state (delay lines, envelopes).
    fn reset(&mut self);
    /// Process in place. `pos` is the offset of the first frame within the
    /// processed range, which lets position-dependent effects (fades) work in
    /// preview loops as well as offline.
    fn process(&mut self, pos: u64, bufs: &mut [&mut [f32]]);
    /// Frames the output lags the input (lookahead, FFT blocks). Offline
    /// rendering compensates so results line up with the original; preview
    /// just hears it late.
    fn latency(&self) -> usize {
        0
    }
    /// Processing is over for good: called on the thread that has been
    /// calling [`process`](Self::process), just before the processor is
    /// retired (the engine, when a preview processor is replaced) or at the
    /// end of an offline render. Hosted plugins use it to leave their
    /// processing state on the audio thread, as CLAP and VST3 require.
    /// Realtime-safe. Built-in effects have nothing to do.
    fn stop(&mut self) {}
}

/// How an effect relates to the selection's length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Render {
    /// Same length out as in; streamable; previewable.
    InPlace,
    /// Output continues for up to this many seconds after the input ends
    /// (echo/reverb tails). Previewable without the tail.
    Tail(f32),
    /// Needs the whole selection at once (e.g. Reverse). No live preview.
    Offline,
}

/// A named set of parameter values, offered in the effect dialog's Preset
/// list. `values` are in [`Effect::params`] order, one per parameter.
#[derive(Debug, Clone, Copy)]
pub struct Preset {
    pub name: &'static str,
    pub values: &'static [f32],
}

pub trait Effect: Sync {
    fn id(&self) -> &'static str;
    /// Menu label; may contain an `&` mnemonic.
    fn name(&self) -> &'static str;
    fn category(&self) -> Category;
    fn params(&self) -> &'static [ParamSpec] {
        &[]
    }
    /// Presets for the dialog's Preset list. Empty means no list.
    fn presets(&self) -> &'static [Preset] {
        &[]
    }
    /// Generators write a new signal (ignoring their input); see
    /// [`generators`]. Their dialog adds Length and Placement.
    fn is_generator(&self) -> bool {
        false
    }
    fn render(&self) -> Render {
        Render::InPlace
    }
    /// Build a processor. Offline effects may return a no-op processor.
    fn create(&self, ctx: &Ctx, params: &[f32]) -> Box<dyn Processor>;
    /// Offline effects implement this instead of meaningful processing.
    /// `input` is the selection, planar; channels may be resized (all to
    /// the same length) to change the selection's length (Time, Pitch in
    /// Rate mode). `rate` is the sample rate.
    fn offline(&self, _input: &mut [Vec<f32>], _params: &[f32], _rate: f32) {}
    /// [`offline`](Self::offline), reporting progress and checking for
    /// pause and cancel as it goes (at least every few tens of ms). It owns
    /// the progress's total, done count and stage while it runs. On
    /// `Err(Cancelled)` the contents of `input` are unspecified. The default
    /// checks once and runs `offline` (the total stays unknown); slow
    /// effects override this and have `offline` call it with
    /// [`Progress::none`].
    fn offline_progress(
        &self,
        input: &mut [Vec<f32>],
        params: &[f32],
        rate: f32,
        progress: &Progress,
    ) -> Result<(), Cancelled> {
        progress.check()?;
        self.offline(input, params, rate);
        Ok(())
    }

    fn defaults(&self) -> Vec<f32> {
        self.params().iter().map(|p| p.default).collect()
    }
    /// Menu label without mnemonic, for speech and dialog titles.
    fn plain_name(&self) -> String {
        self.name().replace('&', "")
    }
}

pub fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn gain_to_db(g: f32) -> f32 {
    20.0 * g.max(1e-12).log10()
}

/// Helpers for testing operations that take a [`Progress`] (the same as
/// fastedit-core's, whose test helpers aren't visible here).
#[cfg(test)]
pub(crate) mod test_util {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use fastedit_core::Progress;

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

    /// Run `work(progress)` on a thread, wait until `ready`, cancel, and
    /// return the result and how long it took to stop. If the work got to
    /// the end in the moment between `ready` and the cancel (a busy test
    /// machine can deschedule this thread for a while), it's tried again,
    /// up to five times.
    /// True on CI (GitHub Actions sets `CI`). Tests that measure how fast a
    /// cancel lands mid-job need a reasonably quiet machine: on slow shared
    /// runners the job can finish before the cancel arrives, every retry.
    /// They skip there; cancelling itself is covered by other tests.
    pub(crate) fn on_ci() -> bool {
        std::env::var_os("CI").is_some()
    }

    pub(crate) fn cancel_when<T: Send + 'static>(
        ready: impl Fn(&Progress) -> bool,
        work: impl Fn(&Progress) -> T + Send + Sync + 'static,
    ) -> (T, Duration) {
        let work = std::sync::Arc::new(work);
        for _ in 0..5 {
            let p = Progress::new();
            let (q, w) = (p.clone(), work.clone());
            let worker = std::thread::spawn(move || w(&q));
            wait_for("the work to get going", || ready(&p) || worker.is_finished());
            if worker.is_finished() {
                // Finished before we could cancel (a slow or busy machine):
                // try again.
                let _ = worker.join();
                continue;
            }
            let t = Instant::now();
            p.cancel();
            let r = worker.join().unwrap();
            let took = t.elapsed();
            if p.fraction() != Some(1.0) {
                return (r, took);
            }
        }
        panic!("the work always finished before the cancel arrived");
    }

    /// Planar copy of every sample.
    pub(crate) fn samples(a: &fastedit_core::Audio) -> Vec<Vec<f32>> {
        let mut v: Vec<Vec<f32>> = (0..a.channels()).map(|_| Vec::with_capacity(a.len())).collect();
        a.for_each_chunk(0..a.len(), |_, c| {
            for (d, s) in v.iter_mut().zip(c) {
                d.extend_from_slice(s);
            }
        });
        v
    }
}
