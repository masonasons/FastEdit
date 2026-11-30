//! FastEdit effects.
//!
//! Every effect is a [`Processor`] that works in place on planar blocks, so
//! the same code serves realtime preview (on the audio thread, with live
//! parameter changes) and offline rendering. Processors must not allocate,
//! lock or block in `process`/`set_params`.

mod biquad;
mod effects;
/// Ports of FastPlay's effects (C:\stuff\fastplay\src).
mod fastplay;
mod render;

pub use effects::registry;
pub use render::{Rendered, apply, prepare_ctx};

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
        Self { id, name, unit, kind: ParamKind::Number { min, max, step, digits }, default }
    }
    pub const fn choice(id: &'static str, name: &'static str, options: &'static [&'static str], default: usize) -> Self {
        Self { id, name, unit: "", kind: ParamKind::Choice(options), default: default as f32 }
    }
    pub const fn toggle(id: &'static str, name: &'static str, default: bool) -> Self {
        Self { id, name, unit: "", kind: ParamKind::Toggle, default: if default { 1.0 } else { 0.0 } }
    }

    pub fn clamp(&self, v: f32) -> f32 {
        match self.kind {
            ParamKind::Number { min, max, .. } => v.clamp(min, max),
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
    fn render(&self) -> Render {
        Render::InPlace
    }
    /// Build a processor. Offline effects may return a no-op processor.
    fn create(&self, ctx: &Ctx, params: &[f32]) -> Box<dyn Processor>;
    /// Offline effects implement this instead of meaningful processing.
    fn offline(&self, _input: &mut [Vec<f32>], _params: &[f32]) {}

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
