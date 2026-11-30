//! Small DSP building blocks shared by FastPlay's effects (port of
//! fastplay/src/reverb/dsp.h). Everything here is allocation free and safe to
//! use on the audio thread.

// A port of FastPlay's general DSP toolkit; not every piece is used yet.
#![allow(dead_code)]

pub const PI: f32 = std::f32::consts::PI;
pub const TWO_PI: f32 = std::f32::consts::TAU;

#[inline]
pub fn db_to_gain(db: f32) -> f32 {
    10.0f32.powf(db * 0.05)
}

#[inline]
pub fn gain_to_db(gain: f32) -> f32 {
    if gain <= 1e-9 { -180.0 } else { 20.0 * gain.log10() }
}

/// Clamp that, like the C++ original, never panics (NaN passes through unchanged).
#[inline]
pub fn clampf(v: f32, lo: f32, hi: f32) -> f32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Flush denormals to zero to keep filters from slowing down when idle.
#[inline]
pub fn undenormal(v: f32) -> f32 {
    if v.abs() < 1e-30 { 0.0 } else { v }
}

/// Left/right gains of a pan law.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StereoGain {
    pub left: f32,
    pub right: f32,
}

/// BASS style linear pan (-1 left .. +1 right): the louder channel stays at unity.
pub fn pan_linear(pan: f32) -> StereoGain {
    let pan = clampf(pan, -1.0, 1.0);
    StereoGain { left: if pan > 0.0 { 1.0 - pan } else { 1.0 }, right: if pan < 0.0 { 1.0 + pan } else { 1.0 } }
}

/// "Log curve" pan: pan is in dB units -100..100; the channel opposite the pan
/// direction is attenuated by |pan| dB, the near channel stays at unity.
pub fn pan_db(pan: f32) -> StereoGain {
    let pan = clampf(pan, -100.0, 100.0);
    if pan > 0.0 {
        StereoGain { left: db_to_gain(-pan), right: 1.0 }
    } else if pan < 0.0 {
        StereoGain { left: 1.0, right: db_to_gain(pan) }
    } else {
        StereoGain { left: 1.0, right: 1.0 }
    }
}

/// Constant power pan (-3 dB centre), pan -1 .. +1.
pub fn pan_constant_power(pan: f32) -> StereoGain {
    let pan = clampf(pan, -1.0, 1.0);
    let angle = (pan + 1.0) * 0.25 * PI; // 0 .. pi/2
    StereoGain { left: angle.cos(), right: angle.sin() }
}

/// Linear parameter smoother: ramps towards a target over a fixed number of
/// samples to avoid zipper noise when gains change.
#[derive(Debug, Clone, Copy, Default)]
pub struct Smoother {
    current: f32,
    target: f32,
    step: f32,
    remaining: i32,
}

impl Smoother {
    pub fn new(value: f32) -> Self {
        Self { current: value, target: value, step: 0.0, remaining: 0 }
    }
    pub fn reset(&mut self, value: f32) {
        self.current = value;
        self.target = value;
        self.remaining = 0;
        self.step = 0.0;
    }
    pub fn set_target(&mut self, target: f32, ramp_samples: i32) {
        self.target = target;
        if ramp_samples <= 0 || (target - self.current).abs() < 1e-7 {
            self.current = target;
            self.remaining = 0;
            self.step = 0.0;
            return;
        }
        self.remaining = ramp_samples;
        self.step = (target - self.current) / ramp_samples as f32;
    }
    #[inline]
    pub fn next(&mut self) -> f32 {
        if self.remaining > 0 {
            self.current += self.step;
            self.remaining -= 1;
            if self.remaining == 0 {
                self.current = self.target;
            }
        }
        self.current
    }
    #[inline]
    pub fn skip(&mut self, n: i32) {
        if self.remaining <= 0 {
            return;
        }
        if n >= self.remaining {
            self.current = self.target;
            self.remaining = 0;
        } else {
            self.current += self.step * n as f32;
            self.remaining -= n;
        }
    }
    pub fn current(&self) -> f32 {
        self.current
    }
    pub fn target(&self) -> f32 {
        self.target
    }
    pub fn is_ramping(&self) -> bool {
        self.remaining > 0
    }
}

/// One pole low pass. Cheap and click free.
#[derive(Debug, Clone, Copy)]
pub struct OnePole {
    a0: f32,
    b1: f32,
    z: f32,
}

impl Default for OnePole {
    fn default() -> Self {
        Self { a0: 1.0, b1: 0.0, z: 0.0 }
    }
}

impl OnePole {
    pub fn set_lowpass(&mut self, cutoff_hz: f32, sample_rate: f32) {
        let x = (-TWO_PI * clampf(cutoff_hz, 1.0, sample_rate * 0.499) / sample_rate).exp();
        self.a0 = 1.0 - x;
        self.b1 = x;
    }
    #[inline]
    pub fn process(&mut self, input: f32) -> f32 {
        self.z = undenormal(self.a0 * input + self.b1 * self.z);
        self.z
    }
    #[inline]
    pub fn process_highpass(&mut self, input: f32) -> f32 {
        input - self.process(input)
    }
    pub fn reset(&mut self) {
        self.z = 0.0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiquadType {
    LowPass,
    HighPass,
    BandPass,
    Notch,
    Peak,
    LowShelf,
    HighShelf,
    AllPass,
}

/// RBJ biquad, transposed direct form II. Coefficients computed in double.
///
/// Single precision: keep it well above a few hertz. A 1 Hz low or high pass gets a pole outside the unit
/// circle at 44.1 kHz and slowly blows up; use `crate::biquad` (all double) for filters that may go that low.
#[derive(Debug, Clone, Copy)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Default for Biquad {
    fn default() -> Self {
        Self { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0, z1: 0.0, z2: 0.0 }
    }
}

impl Biquad {
    pub fn set(&mut self, kind: BiquadType, freq_hz: f32, q: f32, gain_db: f32, sample_rate: f32) {
        let w0 = 2.0 * std::f64::consts::PI * clampf(freq_hz, 1.0, sample_rate * 0.499) as f64 / sample_rate as f64;
        let (cw, sw) = (w0.cos(), w0.sin());
        let q = if q < 0.01 { 0.01 } else { q as f64 };
        let a = 10f64.powf(gain_db as f64 / 40.0);
        let alpha = sw / (2.0 * q);
        let (b0, b1, b2, a0, a1, a2);
        match kind {
            BiquadType::LowPass => {
                (b0, b1, b2) = ((1.0 - cw) / 2.0, 1.0 - cw, (1.0 - cw) / 2.0);
                (a0, a1, a2) = (1.0 + alpha, -2.0 * cw, 1.0 - alpha);
            }
            BiquadType::HighPass => {
                (b0, b1, b2) = ((1.0 + cw) / 2.0, -(1.0 + cw), (1.0 + cw) / 2.0);
                (a0, a1, a2) = (1.0 + alpha, -2.0 * cw, 1.0 - alpha);
            }
            BiquadType::BandPass => {
                (b0, b1, b2) = (alpha, 0.0, -alpha);
                (a0, a1, a2) = (1.0 + alpha, -2.0 * cw, 1.0 - alpha);
            }
            BiquadType::Notch => {
                (b0, b1, b2) = (1.0, -2.0 * cw, 1.0);
                (a0, a1, a2) = (1.0 + alpha, -2.0 * cw, 1.0 - alpha);
            }
            BiquadType::AllPass => {
                (b0, b1, b2) = (1.0 - alpha, -2.0 * cw, 1.0 + alpha);
                (a0, a1, a2) = (1.0 + alpha, -2.0 * cw, 1.0 - alpha);
            }
            BiquadType::Peak => {
                (b0, b1, b2) = (1.0 + alpha * a, -2.0 * cw, 1.0 - alpha * a);
                (a0, a1, a2) = (1.0 + alpha / a, -2.0 * cw, 1.0 - alpha / a);
            }
            BiquadType::LowShelf => {
                let s = 2.0 * a.sqrt() * alpha;
                b0 = a * ((a + 1.0) - (a - 1.0) * cw + s);
                b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cw);
                b2 = a * ((a + 1.0) - (a - 1.0) * cw - s);
                a0 = (a + 1.0) + (a - 1.0) * cw + s;
                a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cw);
                a2 = (a + 1.0) + (a - 1.0) * cw - s;
            }
            BiquadType::HighShelf => {
                let s = 2.0 * a.sqrt() * alpha;
                b0 = a * ((a + 1.0) + (a - 1.0) * cw + s);
                b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cw);
                b2 = a * ((a + 1.0) + (a - 1.0) * cw - s);
                a0 = (a + 1.0) - (a - 1.0) * cw + s;
                a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cw);
                a2 = (a + 1.0) - (a - 1.0) * cw - s;
            }
        }
        self.b0 = (b0 / a0) as f32;
        self.b1 = (b1 / a0) as f32;
        self.b2 = (b2 / a0) as f32;
        self.a1 = (a1 / a0) as f32;
        self.a2 = (a2 / a0) as f32;
    }
    #[inline]
    pub fn process(&mut self, input: f32) -> f32 {
        let out = self.b0 * input + self.z1;
        self.z1 = self.b1 * input - self.a1 * out + self.z2;
        self.z2 = undenormal(self.b2 * input - self.a2 * out);
        out
    }
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// 4 point cubic Hermite interpolation between y1 and y2 (y0, y3 neighbours).
#[inline]
pub fn hermite4(frac: f32, y0: f32, y1: f32, y2: f32, y3: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * frac + c2) * frac + c1) * frac + c0
}

#[derive(Debug, Clone, Copy)]
pub struct Xorshift32 {
    pub s: u32,
}

impl Default for Xorshift32 {
    fn default() -> Self {
        Self { s: 0x9E37_79B9 }
    }
}

impl Xorshift32 {
    #[inline]
    pub fn next(&mut self) -> u32 {
        self.s ^= self.s << 13;
        self.s ^= self.s >> 17;
        self.s ^= self.s << 5;
        self.s
    }
    /// Uniform in [0, 1).
    #[inline]
    pub fn next_unit(&mut self) -> f32 {
        (self.next() >> 8) as f32 * (1.0 / 16_777_216.0)
    }
}

/// Checks every FastPlay port's effect should pass.
#[cfg(test)]
pub mod test_support {
    use super::Xorshift32;
    use crate::{Ctx, Effect, ParamKind, Render};

    pub fn ctx(rate: f32, channels: usize) -> Ctx {
        Ctx { rate, channels, range_len: 0, peak: vec![1.0; channels] }
    }

    /// Block sizes that cross any internal chunking at odd places.
    const BLOCKS: [usize; 6] = [1, 63, 64, 65, 500, 4096];

    /// Run `effect` over `frames` frames of `input(channel, frame)`, in blocks of varying size.
    pub fn run(
        effect: &dyn Effect,
        rate: f32,
        channels: usize,
        params: &[f32],
        frames: usize,
        input: impl Fn(usize, usize) -> f32,
    ) -> Vec<Vec<f32>> {
        let mut bufs: Vec<Vec<f32>> = (0..channels).map(|ch| (0..frames).map(|i| input(ch, i)).collect()).collect();
        let mut proc = effect.create(&ctx(rate, channels), params);
        proc.reset();
        let (mut pos, mut k) = (0, 0);
        while pos < frames {
            let n = BLOCKS[k % BLOCKS.len()].min(frames - pos);
            k += 1;
            let mut refs: Vec<&mut [f32]> = bufs.iter_mut().map(|b| &mut b[pos..pos + n]).collect();
            proc.process(pos as u64, &mut refs);
            pos += n;
        }
        bufs
    }

    pub fn silence_in_silence_out(effect: &dyn Effect) {
        for channels in [1, 2] {
            let out = run(effect, 48000.0, channels, &effect.defaults(), 48000, |_, _| 0.0);
            for (ch, b) in out.iter().enumerate() {
                assert!(b.iter().all(|&s| s == 0.0), "{}: {channels} channel(s), channel {ch} not silent", effect.id());
            }
        }
    }

    fn energy(b: &[f32]) -> f64 {
        b.iter().map(|&s| s as f64 * s as f64).sum()
    }

    /// An impulse gives a tail that is there, stays finite, and is at least 60 dB down by the end of
    /// the effect's tail length.
    pub fn impulse_decays(effect: &dyn Effect, params: &[f32]) {
        let Render::Tail(secs) = effect.render() else { panic!("{} has no tail", effect.id()) };
        let rate = 16000.0;
        let frames = (secs * rate) as usize;
        let second = rate as usize;
        for channels in [1, 2] {
            let out = run(effect, rate, channels, params, frames, |_, i| if i == 0 { 1.0 } else { 0.0 });
            for (ch, b) in out.iter().enumerate() {
                assert!(b.iter().all(|s| s.is_finite()), "{}: non-finite output", effect.id());
                // Skip the dry impulse itself.
                let early = energy(&b[1..second]);
                let late = energy(&b[frames - second..]);
                assert!(early > 1e-8, "{}: no reverb on channel {ch} with {params:?}", effect.id());
                assert!(
                    late < early * 1e-6,
                    "{}: {channels} ch, channel {ch}: tail {late:e} against {early:e} with {params:?}",
                    effect.id()
                );
            }
        }
    }

    fn random_values(effect: &dyn Effect, rng: &mut Xorshift32) -> Vec<f32> {
        effect
            .params()
            .iter()
            .map(|p| match p.kind {
                ParamKind::Number { min, max, .. } => {
                    // Mostly anywhere, sometimes pinned to an end of the range.
                    match rng.next() % 8 {
                        0 => min,
                        1 => max,
                        _ => min + (max - min) * rng.next_unit(),
                    }
                }
                ParamKind::Choice(o) => (rng.next() as usize % o.len()) as f32,
                ParamKind::Toggle => (rng.next() & 1) as f32,
            })
            .collect()
    }

    /// Noise in, every parameter changed at random between blocks: the output stays finite and sane,
    /// and channels past the stereo pair pass through untouched.
    pub fn live_parameter_changes(effect: &dyn Effect) {
        let rate = 44100.0;
        for channels in [1, 2, 3] {
            let mut rng = Xorshift32::default();
            let mut proc = effect.create(&ctx(rate, channels), &effect.defaults());
            proc.reset();
            let mut bufs = vec![vec![0.0f32; 4096]; channels];
            let mut done = 0;
            let mut k = 0;
            while done < (rate * 4.0) as usize {
                let n = BLOCKS[k % BLOCKS.len()].max(37);
                k += 1;
                let input: Vec<Vec<f32>> =
                    (0..channels).map(|_| (0..n).map(|_| rng.next_unit() * 2.0 - 1.0).collect()).collect();
                for (b, x) in bufs.iter_mut().zip(&input) {
                    b[..n].copy_from_slice(x);
                }
                proc.set_params(&random_values(effect, &mut rng));
                let mut refs: Vec<&mut [f32]> = bufs.iter_mut().map(|b| &mut b[..n]).collect();
                proc.process(done as u64, &mut refs);
                for (ch, b) in bufs.iter().enumerate() {
                    for (&y, &x) in b[..n].iter().zip(&input[ch]) {
                        assert!(y.is_finite() && y.abs() < 100.0, "{}: {channels} ch: sample {y}", effect.id());
                        if ch >= 2 {
                            assert_eq!(y, x, "{}: channel {ch} was not passed through", effect.id());
                        }
                    }
                }
                done += n;
            }
            // And, back at the defaults, it still dies away once the input stops.
            proc.set_params(&effect.defaults());
            let mut last = 0.0f64;
            for _ in 0..(rate as usize * 10 / 4096) {
                for b in bufs.iter_mut() {
                    b.fill(0.0);
                }
                let mut refs: Vec<&mut [f32]> = bufs.iter_mut().map(|b| &mut b[..]).collect();
                proc.process(0, &mut refs);
                last = bufs.iter().map(|b| energy(b)).sum();
                assert!(last.is_finite());
            }
            assert!(last < 1e-10, "{}: {channels} ch: still {last:e} after 10 s of silence", effect.id());
        }
    }

    pub fn presets_fit_params(effect: &dyn Effect) {
        let params = effect.params();
        assert!(!effect.presets().is_empty());
        for preset in effect.presets() {
            assert_eq!(preset.values.len(), params.len(), "{}: preset {}", effect.id(), preset.name);
            for (v, p) in preset.values.iter().zip(params) {
                let ok = match p.kind {
                    ParamKind::Number { min, max, .. } => (min..=max).contains(v),
                    ParamKind::Choice(o) => v.fract() == 0.0 && (0.0..o.len() as f32).contains(v),
                    ParamKind::Toggle => *v == 0.0 || *v == 1.0,
                };
                assert!(ok, "{}: preset {}: {} = {v} out of range", effect.id(), preset.name, p.id);
            }
        }
        for p in params {
            assert_eq!(p.clamp(p.default), p.default, "{}: default of {} out of range", effect.id(), p.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoother_ramps_and_lands() {
        let mut s = Smoother::new(0.0);
        s.set_target(1.0, 4);
        let v: Vec<f32> = (0..5).map(|_| s.next()).collect();
        assert_eq!(v, [0.25, 0.5, 0.75, 1.0, 1.0]);
        s.set_target(0.0, 10);
        s.skip(20);
        assert_eq!(s.current(), 0.0);
        assert!(!s.is_ramping());
    }

    #[test]
    fn biquad_lowpass_passes_dc() {
        let mut b = Biquad::default();
        b.set(BiquadType::LowPass, 1000.0, 0.707, 0.0, 48000.0);
        let mut y = 0.0;
        for _ in 0..10_000 {
            y = b.process(1.0);
        }
        assert!((y - 1.0).abs() < 1e-4);
    }

    #[test]
    fn pans() {
        assert_eq!(pan_linear(0.5), StereoGain { left: 0.5, right: 1.0 });
        assert_eq!(pan_db(0.0), StereoGain { left: 1.0, right: 1.0 });
        let c = pan_constant_power(0.0);
        assert!((c.left - c.right).abs() < 1e-6);
    }
}
