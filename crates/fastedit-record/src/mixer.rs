//! The mixer: reads every source's ring at the recording's pace (the wall
//! clock), keeps each one's backlog near a target by reading a hair faster
//! or slower (its clock drifts against ours), adds them up and queues the
//! mix for the UI.
//!
//! The drift correction follows FastRoute's ring (`capture.cpp`):
//! Catmull-Rom interpolation, which at a ratio of exactly 1 with no
//! fraction is bit-for-bit passthrough, and a correction capped at a quarter
//! of one percent (about four cents, not heard as pitch). The backlog
//! absorbs packet jitter; the correction is only for drift, so it's slow
//! (it follows a smoothed backlog) and weak.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// How much each source keeps queued: room for packet jitter.
const TARGET_SECS: f64 = 0.12;
/// The largest correction (a quarter of one percent).
const MAX_DRIFT: f64 = 0.0025;
/// How often the mixer runs.
const TICK: Duration = Duration::from_millis(10);

/// Catmull-Rom through p1..p2 (p0 and p3 around them); x = 0 gives p1.
fn interp(p0: f32, p1: f32, p2: f32, p3: f32, x: f64) -> f32 {
    let (p0, p1, p2, p3) = (p0 as f64, p1 as f64, p2 as f64, p3 as f64);
    let a = 2.0 * p1;
    let b = p2 - p0;
    let c = 2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3;
    let d = 3.0 * (p1 - p2) + p3 - p0;
    (0.5 * (a + x * (b + x * (c + x * d)))) as f32
}

/// One source's side of the mixer.
pub(crate) struct Input {
    rx: rtrb::Consumer<f32>,
    ch: usize,
    /// Frames taken from the ring and not yet fully used (interleaved).
    buf: Vec<f32>,
    /// Read position in `buf`, in frames (with a fraction).
    pos: f64,
    /// The frame before `buf[0]` (for interpolation).
    hist: Vec<f32>,
    target: f64,
    /// Smoothed backlog, in frames.
    depth: f64,
    /// Started: it filled to the target once; reset when it runs dry.
    primed: bool,
}

impl Input {
    pub(crate) fn new(rx: rtrb::Consumer<f32>, ch: usize, rate: u32) -> Self {
        let target = TARGET_SECS * rate as f64;
        Input { rx, ch, buf: Vec::new(), pos: 0.0, hist: vec![0.0; ch], target, depth: target, primed: false }
    }

    fn frames(&self) -> usize {
        self.buf.len() / self.ch
    }

    /// Take what has arrived.
    fn pull(&mut self) {
        let n = self.rx.slots() / self.ch * self.ch;
        if let Ok(chunk) = self.rx.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            self.buf.extend_from_slice(a);
            self.buf.extend_from_slice(b);
            chunk.commit_all();
        }
    }

    /// Its stream has ended (the sink was dropped) and everything it sent
    /// has been used: it can go.
    fn finished(&self) -> bool {
        self.rx.is_abandoned() && self.rx.is_empty() && (self.frames() as f64 - self.pos) < 3.0
    }

    /// Drop everything queued (while paused).
    fn discard(&mut self) {
        self.pull();
        self.buf.clear();
        self.pos = 0.0;
        self.primed = false;
    }

    fn at(&self, frame: isize, c: usize) -> f32 {
        if frame < 0 { self.hist[c] } else { self.buf[frame as usize * self.ch + c] }
    }

    /// Add `n` frames of this source into `mix` (interleaved, `self.ch`
    /// channels).
    fn mix_into(&mut self, mix: &mut [f32], n: usize) {
        self.pull();
        let backlog = self.frames() as f64 - self.pos;
        if !self.primed {
            // Wait for a full backlog before starting, so jitter can't run
            // it dry straight away; until then this source adds silence.
            if backlog < self.target {
                return;
            }
            self.primed = true;
            self.depth = backlog;
        }
        // A backlog far past the target (the source caught up after a
        // stall): skip to the target rather than lag behind for ever.
        if backlog > self.target * 4.0 {
            self.pos += backlog - self.target;
        }
        self.depth += (backlog - self.depth) * 0.02;
        let err = (self.depth - self.target) / self.target;
        let ratio = 1.0 + (err * MAX_DRIFT).clamp(-MAX_DRIFT, MAX_DRIFT);
        let have = self.frames();
        let mut pos = self.pos;
        for f in 0..n {
            let i1 = pos as usize;
            if i1 + 2 >= have {
                // Ran dry: silence from here, and wait to refill.
                self.primed = false;
                break;
            }
            let x = pos - i1 as f64;
            for c in 0..self.ch {
                let p0 = self.at(i1 as isize - 1, c);
                let v = interp(p0, self.at(i1 as isize, c), self.at(i1 as isize + 1, c), self.at(i1 as isize + 2, c), x);
                mix[f * self.ch + c] += v;
            }
            pos += ratio;
        }
        if !self.primed {
            // Ran dry: the frame or two left over are stale by the time it
            // refills.
            self.buf.clear();
            self.pos = 0.0;
            return;
        }
        // Forget what's been used, keeping one frame of history.
        let used = (pos as usize).min(have);
        if used > 0 {
            for c in 0..self.ch {
                self.hist[c] = self.buf[(used - 1) * self.ch + c];
            }
            self.buf.drain(..used * self.ch);
        }
        self.pos = pos - used as f64;
    }
}

/// The mixer thread: every tick, as many frames as the wall clock says are
/// due, from every input, into `out`.
pub(crate) fn run(
    new_inputs: std::sync::mpsc::Receiver<Input>,
    mut out: rtrb::Producer<f32>,
    rate: u32,
    ch: usize,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    peak: Arc<AtomicU32>,
) {
    let start = Instant::now();
    let mut done: u64 = 0;
    let mut mix: Vec<f32> = Vec::new();
    let mut inputs: Vec<Input> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(TICK);
        // Streams that opened since the last tick (a source can add more
        // while recording).
        inputs.extend(new_inputs.try_iter());
        // And streams that ended (an app closed a tab) stop costing anything.
        inputs.retain(|i| !i.finished());
        let due = (start.elapsed().as_secs_f64() * rate as f64) as u64;
        // At most a second at a time (after the machine slept, say).
        let n = (due - done).min(rate as u64) as usize;
        done = due;
        if n == 0 {
            continue;
        }
        if paused.load(Ordering::Relaxed) {
            for i in inputs.iter_mut() {
                i.discard();
            }
            continue;
        }
        mix.clear();
        mix.resize(n * ch, 0.0);
        for i in inputs.iter_mut() {
            i.mix_into(&mut mix, n);
        }
        let loudest = mix.iter().fold(0f32, |m, s| m.max(s.abs()));
        // Non-negative floats order the same as their bits.
        peak.fetch_max(loudest.to_bits(), Ordering::Relaxed);
        // The UI reads every few tens of milliseconds; if it ever falls a
        // minute behind, what doesn't fit is lost rather than blocking.
        let room = out.slots() / ch * ch;
        let take = mix.len().min(room);
        if let Ok(mut chunk) = out.write_chunk_uninit(take) {
            let (a, b) = chunk.as_mut_slices();
            for (d, s) in a.iter_mut().chain(b.iter_mut()).zip(&mix[..take]) {
                d.write(*s);
            }
            // SAFETY: every slot was written above.
            unsafe { chunk.commit_all() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(rate: u32) -> (rtrb::Producer<f32>, Input) {
        let (tx, rx) = rtrb::RingBuffer::new(rate as usize * 4);
        (tx, Input::new(rx, 1, rate))
    }

    #[test]
    fn passes_audio_through_unchanged_at_its_own_pace() {
        let rate = 1000;
        let (mut tx, mut inp) = input(rate);
        // Feed a ramp in 10-frame packets and read 10 frames a tick, as
        // the mixer would with a source exactly on time.
        let mut fed = 0f32;
        let mut got = Vec::new();
        for _ in 0..100 {
            for _ in 0..10 {
                tx.push(fed).unwrap();
                fed += 1.0;
            }
            let mut mix = vec![0.0; 10];
            inp.mix_into(&mut mix, 10);
            got.extend(mix);
        }
        // Silence while it primes (the target backlog), then the ramp in
        // order, no gaps or repeats.
        let first = got.iter().position(|&v| v != 0.0).unwrap();
        let ramp: Vec<f32> = got[first..].to_vec();
        for w in ramp.windows(2) {
            assert!((w[1] - w[0] - 1.0).abs() < 0.01, "{:?}", w);
        }
        assert!(first <= 130, "primed after {first} frames");
    }

    #[test]
    fn a_fast_source_is_slowly_pulled_back_without_dropouts() {
        // The source runs 0.1% fast: its backlog would grow for ever; the
        // correction keeps it bounded and the output stays continuous.
        let rate = 1000;
        let (mut tx, mut inp) = input(rate);
        let mut fed = 0.0f64;
        let mut t = 0f32;
        let mut zeros_after_start = 0;
        let mut started = false;
        for _ in 0..20_000 {
            fed += 10.01;
            while fed >= 1.0 {
                fed -= 1.0;
                tx.push((t * 0.01).sin()).unwrap();
                t += 1.0;
            }
            let mut mix = vec![0.0; 10];
            inp.mix_into(&mut mix, 10);
            if mix.iter().any(|v| *v != 0.0) {
                started = true;
            } else if started {
                zeros_after_start += 1;
            }
        }
        let backlog = inp.frames() as f64 - inp.pos;
        assert!(backlog < inp.target * 2.5, "backlog {backlog} kept near the target");
        assert!(zeros_after_start < 3, "{zeros_after_start} silent ticks after starting");
    }

    #[test]
    fn an_ended_stream_is_finished_once_its_audio_is_used() {
        let rate = 1000;
        let (mut tx, mut inp) = input(rate);
        for _ in 0..200 {
            tx.push(0.5).unwrap();
        }
        drop(tx);
        assert!(!inp.finished(), "still has audio to give");
        let mut mix = vec![0.0; 300];
        inp.mix_into(&mut mix, 300);
        assert!(inp.finished());
    }

    #[test]
    fn a_source_that_stops_contributes_silence_and_resumes() {
        let rate = 1000;
        let (mut tx, mut inp) = input(rate);
        for i in 0..300 {
            tx.push(1.0 + i as f32).unwrap();
        }
        let mut mix = vec![0.0; 400];
        inp.mix_into(&mut mix, 400);
        // It ran dry part way through: the rest is silence, nothing panicked.
        assert!(mix[..250].iter().all(|v| *v != 0.0));
        assert!(mix[350..].iter().all(|v| *v == 0.0));
        assert!(!inp.primed);
        for i in 0..200 {
            tx.push(0.5 + i as f32 * 0.0).unwrap();
        }
        let mut mix = vec![0.0; 10];
        inp.mix_into(&mut mix, 10);
        assert!(mix.iter().all(|v| *v == 0.5), "{:?}", mix);
    }
}
