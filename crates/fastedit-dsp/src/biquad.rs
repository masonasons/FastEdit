//! RBJ-cookbook biquads, transposed direct form II, f64 state.

use std::f64::consts::PI;

#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)] // Peak and shelves are kept for future EQs.
pub enum Shape {
    LowPass,
    HighPass,
    BandPass,
    Notch,
    Peak(f64),
    LowShelf(f64),
    HighShelf(f64),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Coefs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Coefs {
    pub fn new(shape: Shape, rate: f64, freq: f64, q: f64) -> Self {
        let f = freq.clamp(1.0, rate * 0.499);
        let w0 = 2.0 * PI * f / rate;
        let (sn, cs) = w0.sin_cos();
        let q = q.max(0.01);
        let alpha = sn / (2.0 * q);
        let (b0, b1, b2, a0, a1, a2) = match shape {
            Shape::LowPass => {
                let b = (1.0 - cs) / 2.0;
                (b, 1.0 - cs, b, 1.0 + alpha, -2.0 * cs, 1.0 - alpha)
            }
            Shape::HighPass => {
                let b = (1.0 + cs) / 2.0;
                (b, -(1.0 + cs), b, 1.0 + alpha, -2.0 * cs, 1.0 - alpha)
            }
            Shape::BandPass => (alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cs, 1.0 - alpha),
            Shape::Notch => (1.0, -2.0 * cs, 1.0, 1.0 + alpha, -2.0 * cs, 1.0 - alpha),
            Shape::Peak(db) => {
                let a = 10f64.powf(db / 40.0);
                (1.0 + alpha * a, -2.0 * cs, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cs, 1.0 - alpha / a)
            }
            Shape::LowShelf(db) => {
                let a = 10f64.powf(db / 40.0);
                let sq = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cs + sq),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cs),
                    a * ((a + 1.0) - (a - 1.0) * cs - sq),
                    (a + 1.0) + (a - 1.0) * cs + sq,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cs),
                    (a + 1.0) + (a - 1.0) * cs - sq,
                )
            }
            Shape::HighShelf(db) => {
                let a = 10f64.powf(db / 40.0);
                let sq = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cs + sq),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cs),
                    a * ((a + 1.0) + (a - 1.0) * cs - sq),
                    (a + 1.0) - (a - 1.0) * cs + sq,
                    2.0 * ((a - 1.0) - (a + 1.0) * cs),
                    (a + 1.0) - (a - 1.0) * cs - sq,
                )
            }
        };
        Self { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct State {
    z1: f64,
    z2: f64,
}

impl State {
    #[inline]
    pub fn tick(&mut self, c: &Coefs, x: f32) -> f32 {
        let x = x as f64;
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y as f32
    }

    pub fn run(&mut self, c: &Coefs, buf: &mut [f32]) {
        for s in buf {
            *s = self.tick(c, *s);
        }
    }
}

/// Fixed-capacity bank: up to `MAX_STAGES` cascaded biquads × `MAX_CH` channels.
pub const MAX_STAGES: usize = 8;
pub const MAX_CH: usize = 32;

pub struct Cascade {
    pub coefs: [Coefs; MAX_STAGES],
    pub stages: usize,
    state: Box<[[State; MAX_STAGES]; MAX_CH]>,
}

impl Cascade {
    pub fn new() -> Self {
        Self { coefs: [Coefs::default(); MAX_STAGES], stages: 0, state: Box::new([[State::default(); MAX_STAGES]; MAX_CH]) }
    }

    pub fn reset(&mut self) {
        for ch in self.state.iter_mut() {
            *ch = [State::default(); MAX_STAGES];
        }
    }

    /// Use `n` stages. Stages coming back into use start from silence, not
    /// from whatever they held when last used.
    pub fn set_stages(&mut self, n: usize) {
        let n = n.min(MAX_STAGES);
        if n > self.stages {
            for ch in self.state.iter_mut() {
                ch[self.stages..n].fill(State::default());
            }
        }
        self.stages = n;
    }

    /// Process frames `from..to` of every channel.
    pub fn process_range(&mut self, bufs: &mut [&mut [f32]], from: usize, to: usize) {
        for (ch, buf) in bufs.iter_mut().enumerate().take(MAX_CH) {
            let buf = &mut buf[from..to];
            for st in 0..self.stages {
                self.state[ch][st].run(&self.coefs[st], buf);
            }
            // Safety net: every design is stable, but coefficients changing
            // very fast between extreme settings can still ring a filter up.
            // Should that ever run away, start this channel afresh rather
            // than let it reach infinity.
            let state = &mut self.state[ch];
            if state[..self.stages].iter().any(|s| !(s.z1.abs() < STATE_GUARD && s.z2.abs() < STATE_GUARD)) {
                *state = [State::default(); MAX_STAGES];
                buf.fill(0.0);
            }
        }
    }
}

/// Far beyond any state a stable filter reaches from sane input.
const STATE_GUARD: f64 = 1e9;

impl Default for Cascade {
    fn default() -> Self {
        Self::new()
    }
}

/// Q values for an N-stage Butterworth cascade (order 2N).
pub fn butterworth_q(stages: usize, k: usize) -> f64 {
    let n = (stages * 2) as f64;
    let theta = PI * (2.0 * k as f64 + 1.0) / (2.0 * n);
    1.0 / (2.0 * theta.sin())
}
