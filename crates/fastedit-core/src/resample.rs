//! A streaming windowed-sinc resampler for interleaved frames (64-tap
//! Kaiser, about 90 dB stop band), used where core must change a rate
//! itself: the Opus encoder, since Opus only takes 8, 12, 16, 24 or 48 kHz.
//! (Copied from `fastedit-record`'s macOS backend, which needed the same
//! thing without depending on core.) Equal rates pass the audio through
//! untouched; output frame 0 lines up with input frame 0.

/// Half the filter's length, in input frames.
pub(crate) const HALF: usize = 32;
const TAPS: usize = 2 * HALF;
/// Filter phases between input frames (linearly interpolated between).
const PHASES: usize = 256;
/// Kaiser window shape (about 90 dB stop band).
const BETA: f64 = 9.0;
/// Pass band, as a fraction of the lower of the two Nyquist frequencies.
const CUTOFF: f64 = 0.92;
/// Input frames held at once.
pub(crate) const CAP: usize = 4096;

pub(crate) struct Resampler {
    ch: usize,
    /// Input frames per output frame.
    step: f64,
    pass: bool,
    /// (PHASES + 1) rows of TAPS coefficients.
    table: Vec<f32>,
    /// Interleaved input not yet used (CAP frames of room).
    buf: Vec<f32>,
    len: usize,
    /// Input position of the next output frame, in frames from `buf[0]`,
    /// and its fraction.
    at: usize,
    frac: f64,
}

impl Resampler {
    pub(crate) fn new(in_rate: f64, out_rate: f64, ch: usize) -> Self {
        let ch = ch.max(1);
        let ok = in_rate.is_finite() && out_rate.is_finite() && in_rate > 0.0 && out_rate > 0.0;
        let step = if ok { (in_rate / out_rate).clamp(1.0 / 64.0, 64.0) } else { 1.0 };
        let pass = (step - 1.0).abs() < 1e-9;
        let mut r = Resampler {
            ch,
            step: if pass { 1.0 } else { step },
            pass,
            table: vec![0.0; (PHASES + 1) * TAPS],
            buf: vec![0.0; CAP * ch],
            len: 0,
            at: 0,
            frac: 0.0,
        };
        if !pass {
            // Silence behind the first frame, so output 0 lines up with input 0.
            r.len = HALF - 1;
            r.at = HALF - 1;
            r.build_table();
        }
        r
    }

    fn build_table(&mut self) {
        let fc = CUTOFF * (1.0 / self.step).min(1.0);
        let i0_beta = bessel_i0(BETA);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut self.table[p * TAPS..(p + 1) * TAPS];
            let mut sum = 0.0;
            for (k, v) in row.iter_mut().enumerate() {
                let d = frac + (HALF - 1) as f64 - k as f64;
                let x = d / HALF as f64;
                let w = if x.abs() >= 1.0 { 0.0 } else { bessel_i0(BETA * (1.0 - x * x).sqrt()) / i0_beta };
                let a = std::f64::consts::PI * fc * d;
                let s = if a.abs() < 1e-12 { 1.0 } else { a.sin() / a };
                let h = fc * s * w;
                *v = h as f32;
                sum += h;
            }
            // Unity gain at DC for every phase.
            if sum.abs() > 1e-12 {
                for v in row.iter_mut() {
                    *v = (*v as f64 / sum) as f32;
                }
            }
        }
    }

    /// Take interleaved input; returns the frames taken (fewer than given
    /// when full: [`pull`](Self::pull) and offer the rest again).
    pub(crate) fn push(&mut self, input: &[f32]) -> usize {
        let ch = self.ch;
        let n = (input.len() / ch).min(CAP - self.len);
        self.buf[self.len * ch..(self.len + n) * ch].copy_from_slice(&input[..n * ch]);
        self.len += n;
        n
    }

    /// Write as many output frames as the input allows into `out`
    /// (interleaved); returns the frames written.
    pub(crate) fn pull(&mut self, out: &mut [f32]) -> usize {
        let ch = self.ch;
        let max = out.len() / ch;
        if self.pass {
            let n = self.len.min(max);
            out[..n * ch].copy_from_slice(&self.buf[..n * ch]);
            self.buf.copy_within(n * ch..self.len * ch, 0);
            self.len -= n;
            return n;
        }
        let mut made = 0;
        while made < max {
            let i0 = self.at + 1 - HALF;
            if i0 + TAPS > self.len {
                break;
            }
            let ph = self.frac * PHASES as f64;
            let pi = (ph as usize).min(PHASES - 1);
            let t = (ph - pi as f64) as f32;
            let a = &self.table[pi * TAPS..(pi + 1) * TAPS];
            let b = &self.table[(pi + 1) * TAPS..(pi + 2) * TAPS];
            let src = &self.buf[i0 * ch..(i0 + TAPS) * ch];
            let o = &mut out[made * ch..(made + 1) * ch];
            o.fill(0.0);
            for k in 0..TAPS {
                let coef = a[k] + (b[k] - a[k]) * t;
                for (c, v) in o.iter_mut().enumerate() {
                    *v += coef * src[k * ch + c];
                }
            }
            made += 1;
            self.frac += self.step;
            let whole = self.frac.floor();
            self.frac -= whole;
            self.at += whole as usize;
        }
        let keep_from = (self.at + 1 - HALF).min(self.len);
        if keep_from > 0 {
            self.buf.copy_within(keep_from * ch..self.len * ch, 0);
            self.len -= keep_from;
            self.at -= keep_from;
        }
        made
    }
}

/// The modified Bessel function of the first kind, order 0.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..200 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-14 {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resample a whole buffer (push / pull until done, then flush).
    fn run(input: &[f32], from: f64, to: f64) -> Vec<f32> {
        let mut r = Resampler::new(from, to, 1);
        let mut out = Vec::new();
        let mut buf = [0f32; 512];
        let mut fed = 0;
        let zeros = [0f32; HALF * 2];
        let mut flushed = false;
        loop {
            if fed < input.len() {
                fed += r.push(&input[fed..]);
            } else if !flushed {
                r.push(&zeros);
                flushed = true;
            }
            let n = r.pull(&mut buf);
            out.extend_from_slice(&buf[..n]);
            if n == 0 && fed >= input.len() && flushed {
                break;
            }
        }
        out
    }

    #[test]
    fn keeps_pitch_level_and_timing() {
        // 1 kHz at 44.1 kHz to 48 kHz: still 1 kHz, same level, aligned.
        let n = 44100;
        let x: Vec<f32> = (0..n).map(|i| (std::f32::consts::TAU * 1000.0 * i as f32 / 44100.0).sin() * 0.5).collect();
        let y = run(&x, 44100.0, 48000.0);
        assert!((y.len() as f64 - 48000.0).abs() < 100.0, "{}", y.len());
        let mid = &y[4800..43200];
        let rms = (mid.iter().map(|v| v * v).sum::<f32>() / mid.len() as f32).sqrt();
        assert!((rms - 0.3536).abs() < 0.005, "{rms}");
        // Same phase as an ideal 1 kHz at 48 kHz.
        for i in [10_000usize, 20_000, 30_000] {
            let ideal = (std::f32::consts::TAU * 1000.0 * i as f32 / 48000.0).sin() * 0.5;
            assert!((y[i] - ideal).abs() < 0.01, "{i}: {} vs {ideal}", y[i]);
        }
    }

    #[test]
    fn equal_rates_pass_through() {
        let x: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let y = run(&x, 48000.0, 48000.0);
        assert_eq!(&y[..1000], &x[..]);
    }
}
