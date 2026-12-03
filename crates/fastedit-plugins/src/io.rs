//! Pieces both formats' processors share: the parameter queues between the
//! UI-thread [`Plugin`](crate::Plugin) and its processor, and the mapping
//! between FastEdit's planar channels and a plugin's main bus.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// One parameter set to one value (CLAP: plain value; VST3: normalised).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParamChange {
    pub id: u32,
    pub value: f64,
}

/// Room for this many changes in flight each way. A dialog moving a slider
/// sends a few per tick; the processor drains them every block.
pub(crate) const QUEUE: usize = 4096;

/// The UI side's ends of a processor's queues, plus the token that tells it
/// whether the processor still exists.
pub(crate) struct UiEnds {
    /// UI → processor: values the host sets.
    pub to_proc: rtrb::Producer<ParamChange>,
    /// Processor → UI: values the plugin reports changing itself (its own
    /// editor, linked parameters).
    pub from_proc: rtrb::Consumer<ParamChange>,
    pub alive: Arc<AtomicBool>,
}

impl UiEnds {
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

/// The processor side's ends.
pub(crate) struct ProcEnds {
    pub from_ui: rtrb::Consumer<ParamChange>,
    pub to_ui: rtrb::Producer<ParamChange>,
    pub alive: Arc<AtomicBool>,
}

impl Drop for ProcEnds {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

pub(crate) fn queues() -> (UiEnds, ProcEnds) {
    let (to_proc, from_ui) = rtrb::RingBuffer::new(QUEUE);
    let (to_ui, from_proc) = rtrb::RingBuffer::new(QUEUE);
    let alive = Arc::new(AtomicBool::new(true));
    (UiEnds { to_proc, from_proc, alive: alive.clone() }, ProcEnds { from_ui, to_ui, alive })
}

/// How FastEdit's channels map onto the plugin's main input and output
/// (FastRoute only ever offered stereo; here any count works):
///
/// - Channels 0 and 1 are the pair. Mono material feeds a stereo input on
///   both sides and takes the average of a stereo output back; a mono-only
///   plugin gets stereo material mixed to mono and its output on both
///   channels.
/// - Channels from 2 up pass through, delayed by the plugin's latency so
///   they stay lined up with the processed pair.
///
/// The plugin's side is given as its main input and output channel buffers
/// (none for a plugin without an input).
pub(crate) struct Router {
    /// Delay lines for channels 2.., each `latency` long.
    delay: Vec<Vec<f32>>,
    delay_at: usize,
}

impl Router {
    /// `channels` is how many FastEdit will hand the processor (more can
    /// come; those pass through undelayed).
    pub fn new(channels: usize, latency: usize) -> Self {
        let extra = channels.saturating_sub(2);
        let delay = if latency > 0 { vec![vec![0.0; latency]; extra] } else { Vec::new() };
        Router { delay, delay_at: 0 }
    }

    pub fn reset(&mut self) {
        for d in self.delay.iter_mut() {
            d.fill(0.0);
        }
        self.delay_at = 0;
    }

    /// Copy frames `off..off + n` of `src` into the plugin's main input
    /// channels (`dst`, each at least `n` long). Extra plugin inputs are
    /// silenced.
    pub fn feed(&self, src: &[&mut [f32]], off: usize, n: usize, dst: &mut [Vec<f32>]) {
        let r = off..off + n;
        let stereo = src.len() >= 2;
        match dst.len() {
            0 => {}
            1 => {
                if stereo {
                    for ((d, l), rr) in dst[0][..n].iter_mut().zip(&src[0][r.clone()]).zip(&src[1][r]) {
                        *d = 0.5 * (l + rr);
                    }
                } else if let Some(s) = src.first() {
                    dst[0][..n].copy_from_slice(&s[r]);
                } else {
                    dst[0][..n].fill(0.0);
                }
            }
            _ => {
                let (left, rest) = dst.split_at_mut(1);
                match src.len() {
                    0 => {
                        left[0][..n].fill(0.0);
                        rest[0][..n].fill(0.0);
                    }
                    1 => {
                        left[0][..n].copy_from_slice(&src[0][r.clone()]);
                        rest[0][..n].copy_from_slice(&src[0][r]);
                    }
                    _ => {
                        left[0][..n].copy_from_slice(&src[0][r.clone()]);
                        rest[0][..n].copy_from_slice(&src[1][r]);
                    }
                }
                for d in rest[1..].iter_mut() {
                    d[..n].fill(0.0);
                }
            }
        }
    }

    /// Write the plugin's main output (`out`, frames `..n`) back into frames
    /// `off..off + n` of `dst`.
    pub fn take(&self, out: &[Vec<f32>], dst: &mut [&mut [f32]], off: usize, n: usize) {
        let r = off..off + n;
        if out.is_empty() {
            return;
        }
        match dst.len() {
            0 => {}
            1 => {
                if out.len() >= 2 {
                    for ((d, l), rr) in dst[0][r].iter_mut().zip(&out[0][..n]).zip(&out[1][..n]) {
                        *d = 0.5 * (l + rr);
                    }
                } else {
                    dst[0][r].copy_from_slice(&out[0][..n]);
                }
            }
            _ => {
                let right = if out.len() >= 2 { &out[1] } else { &out[0] };
                dst[0][r.clone()].copy_from_slice(&out[0][..n]);
                dst[1][r].copy_from_slice(&right[..n]);
            }
        }
    }

    /// Delay channels 2.. of frames `off..off + n` by the latency (in place).
    pub fn delay_extra(&mut self, bufs: &mut [&mut [f32]], off: usize, n: usize) {
        let Some(len) = self.delay.first().map(Vec::len) else { return };
        for (b, line) in bufs.iter_mut().skip(2).zip(self.delay.iter_mut()) {
            let mut at = self.delay_at;
            for s in b[off..off + n].iter_mut() {
                std::mem::swap(s, &mut line[at]);
                at += 1;
                if at == len {
                    at = 0;
                }
            }
        }
        self.delay_at = (self.delay_at + n) % len;
    }
}

/// Values the host has set that the plugin's own state may not show yet,
/// because they're still on their way through a processor's queue (or, for
/// VST3, may not have reached the component). Bounded by the parameter
/// count.
#[derive(Default)]
pub(crate) struct Recent(std::collections::BTreeMap<u32, f64>);

impl Recent {
    pub fn set(&mut self, id: u32, v: f64) {
        self.0.insert(id, v);
    }
    pub fn get(&self, id: u32) -> Option<f64> {
        self.0.get(&id).copied()
    }
    pub fn remove(&mut self, id: u32) {
        self.0.remove(&id);
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn iter(&self) -> impl Iterator<Item = ParamChange> + '_ {
        self.0.iter().map(|(&id, &value)| ParamChange { id, value })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Through a "plugin" with `pin` inputs and `pout` outputs that scales
    /// left by `gain_l` and right by `gain_r`.
    fn run(pin: usize, pout: usize, latency: usize, chans: &mut [Vec<f32>], gain_l: f32, gain_r: f32) {
        let mut r = Router::new(chans.len(), latency);
        let n = chans[0].len();
        let mut ins = vec![vec![0.0; n]; pin];
        let mut outs = vec![vec![0.0; n]; pout];
        {
            let refs: Vec<&mut [f32]> = chans.iter_mut().map(|c| c.as_mut_slice()).collect();
            r.feed(&refs, 0, n, &mut ins);
        }
        for (k, o) in outs.iter_mut().enumerate() {
            let src = &ins[k.min(ins.len() - 1)];
            let g = if k == 0 { gain_l } else { gain_r };
            for (d, s) in o.iter_mut().zip(src) {
                *d = s * g;
            }
        }
        let mut refs: Vec<&mut [f32]> = chans.iter_mut().map(|c| c.as_mut_slice()).collect();
        r.take(&outs, &mut refs, 0, n);
        r.delay_extra(&mut refs, 0, n);
    }

    #[test]
    fn stereo_plugin_on_mono_stereo_and_surround() {
        // Mono material: fed to both sides, the two outputs averaged.
        let mut m = vec![vec![1.0f32; 4]];
        run(2, 2, 0, &mut m, 0.5, 0.25);
        assert_eq!(m[0], vec![0.375; 4]);
        // Stereo: straight through the pair.
        let mut s = vec![vec![1.0f32; 4], vec![2.0; 4]];
        run(2, 2, 0, &mut s, 0.5, 0.5);
        assert_eq!((s[0][0], s[1][0]), (0.5, 1.0));
        // Four channels with 2 frames of latency: 2 and 3 pass through late.
        let mut q = vec![vec![1.0f32; 4], vec![1.0; 4], vec![1.0, 2.0, 3.0, 4.0], vec![5.0, 6.0, 7.0, 8.0]];
        run(2, 2, 2, &mut q, 1.0, 1.0);
        assert_eq!(q[2], vec![0.0, 0.0, 1.0, 2.0]);
        assert_eq!(q[3], vec![0.0, 0.0, 5.0, 6.0]);
    }

    #[test]
    fn mono_plugin_on_stereo() {
        let mut s = vec![vec![1.0f32; 4], vec![3.0; 4]];
        run(1, 1, 0, &mut s, 2.0, 2.0);
        // (1 + 3) / 2 * 2 on both sides.
        assert_eq!((s[0][0], s[1][0]), (4.0, 4.0));
    }
}
