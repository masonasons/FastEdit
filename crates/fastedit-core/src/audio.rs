//! Sample storage.
//!
//! Audio is stored as a *piece table*: an ordered list of [`Piece`]s, each a
//! window onto an immutable, reference-counted [`Block`] of planar `f32`
//! samples. Cutting, pasting, deleting and cropping only rearrange pieces, so
//! they are O(pieces) regardless of file length, and cloning an [`Audio`] (for
//! undo, or to hand a snapshot to the playback thread) is cheap.

use std::ops::Range;
use std::sync::Arc;

use crate::storage::{self, DiskBlock};

/// Frames per block when building new audio. Large enough to keep the piece
/// list short, small enough that partial edits don't copy much, and that a
/// small piece kept from a long sound doesn't keep much else alive.
pub const BLOCK_FRAMES: usize = 1 << 18;

/// Frames handled at a time when audio is built from other audio.
const CHUNK: usize = 1 << 16;

/// Immutable planar sample storage. Every channel has the same length.
/// The samples live in RAM, or in the disk cache (see [`crate::storage`]),
/// depending on the setting when the block was made.
#[derive(Debug)]
pub struct Block {
    len: usize,
    channels: usize,
    data: Data,
}

#[derive(Debug)]
enum Data {
    Heap(Vec<Box<[f32]>>),
    Disk(DiskBlock),
}

impl Block {
    /// A block holding `chans` (equal lengths): written to the disk cache
    /// if that's on, otherwise kept as they are.
    pub fn new(chans: Vec<Vec<f32>>) -> Self {
        let len = chans.first().map_or(0, Vec::len);
        assert!(chans.iter().all(|c| c.len() == len), "ragged block");
        let refs: Vec<&[f32]> = chans.iter().map(Vec::as_slice).collect();
        if let Some(d) = DiskBlock::write(&refs) {
            return Self { len, channels: chans.len(), data: Data::Disk(d) };
        }
        Self::heap(chans.into_iter().map(Vec::into_boxed_slice).collect())
    }

    /// A block copied from `chans` (equal lengths): into the disk cache if
    /// that's on, otherwise onto the heap.
    pub fn from_slices(chans: &[&[f32]]) -> Self {
        let len = chans.first().map_or(0, |c| c.len());
        assert!(chans.iter().all(|c| c.len() == len), "ragged block");
        if let Some(d) = DiskBlock::write(chans) {
            return Self { len, channels: chans.len(), data: Data::Disk(d) };
        }
        Self::heap(chans.iter().map(|c| Box::from(*c)).collect())
    }

    /// A block in RAM, whatever the setting.
    fn heap(chans: Vec<Box<[f32]>>) -> Self {
        let len = chans.first().map_or(0, |c| c.len());
        storage::count_heap(len * chans.len() * size_of::<f32>(), true);
        Self { len, channels: chans.len(), data: Data::Heap(chans) }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// Whether the samples are in the disk cache.
    pub fn on_disk(&self) -> bool {
        matches!(self.data, Data::Disk(_))
    }

    #[inline]
    fn chan(&self, ch: usize) -> &[f32] {
        match &self.data {
            Data::Heap(c) => &c[ch],
            Data::Disk(d) => d.chan(ch, self.len),
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        if let Data::Heap(_) = self.data {
            storage::count_heap(self.len * self.channels * size_of::<f32>(), false);
        }
    }
}

#[derive(Debug, Clone)]
struct Piece {
    block: Arc<Block>,
    off: usize,
    len: usize,
}

/// A run of audio: sample rate, channel count and the samples themselves.
#[derive(Debug, Clone)]
pub struct Audio {
    rate: u32,
    channels: usize,
    pieces: Vec<Piece>,
    /// `starts[i]` is the frame index at which `pieces[i]` begins.
    starts: Vec<usize>,
    len: usize,
}

impl Audio {
    pub fn empty(rate: u32, channels: usize) -> Self {
        assert!(channels > 0, "audio needs at least one channel");
        Self { rate, channels, pieces: Vec::new(), starts: Vec::new(), len: 0 }
    }

    /// Build from planar channel data (equal lengths), splitting into blocks.
    pub fn from_planar(rate: u32, chans: Vec<Vec<f32>>) -> Self {
        let channels = chans.len();
        let mut a = Self::empty(rate, channels);
        let len = chans.first().map_or(0, Vec::len);
        assert!(chans.iter().all(|c| c.len() == len), "ragged channels");
        if len == 0 {
            return a;
        }
        if len <= BLOCK_FRAMES {
            a.push_block(Arc::new(Block::new(chans)));
            return a;
        }
        if storage::disk_cache_on() {
            // Straight from the channels to the cache files: no copy in RAM.
            for start in (0..len).step_by(BLOCK_FRAMES) {
                let end = (start + BLOCK_FRAMES).min(len);
                let refs: Vec<&[f32]> = chans.iter().map(|c| &c[start..end]).collect();
                a.push_block(Arc::new(Block::from_slices(&refs)));
            }
            return a;
        }
        // In RAM: split one channel at a time and free it before the next,
        // so the copy costs one channel's worth of memory, not the whole.
        let mut split: Vec<std::vec::IntoIter<Box<[f32]>>> = Vec::with_capacity(channels);
        for c in chans {
            let parts: Vec<Box<[f32]>> = c.chunks(BLOCK_FRAMES).map(Box::from).collect();
            drop(c);
            split.push(parts.into_iter());
        }
        loop {
            let block: Vec<Box<[f32]>> = split.iter_mut().filter_map(Iterator::next).collect();
            if block.len() < channels {
                break;
            }
            a.push_block(Arc::new(Block::heap(block)));
        }
        a
    }

    /// Silence of the given length. Every piece shares one block of zeros
    /// (in RAM, at most [`BLOCK_FRAMES`] long), so long silence costs
    /// next to nothing.
    pub fn silence(rate: u32, channels: usize, frames: usize) -> Self {
        let mut a = Self::empty(rate, channels);
        if frames == 0 {
            return a;
        }
        let n = frames.min(BLOCK_FRAMES);
        let zeros = Arc::new(Block::heap((0..channels).map(|_| vec![0.0f32; n].into_boxed_slice()).collect()));
        let mut left = frames;
        while left > 0 {
            let k = left.min(n);
            a.starts.push(a.len);
            a.pieces.push(Piece { block: zeros.clone(), off: 0, len: k });
            a.len += k;
            left -= k;
        }
        a
    }

    fn push_block(&mut self, block: Arc<Block>) {
        let len = block.len();
        if len == 0 {
            return;
        }
        assert_eq!(block.channels, self.channels, "channel count mismatch");
        self.starts.push(self.len);
        self.pieces.push(Piece { block, off: 0, len });
        self.len += len;
    }

    /// Whether any of this audio's samples are in the disk cache.
    pub fn on_disk(&self) -> bool {
        self.pieces.iter().any(|p| p.block.on_disk())
    }

    /// Bring the disk-cached samples in `range` into RAM now, on this thread
    /// (a read per memory page), so that reading them soon after (on the
    /// audio thread) doesn't wait for the disk. Does nothing for samples
    /// in RAM.
    pub fn prefetch(&self, range: Range<usize>) {
        let range = range.start.min(self.len)..range.end.min(self.len);
        if range.is_empty() {
            return;
        }
        let mut i = self.piece_at(range.start);
        let mut pos = range.start;
        while pos < range.end {
            let p = &self.pieces[i];
            let in_piece = pos - self.starts[i];
            let n = (p.len - in_piece).min(range.end - pos);
            if let Data::Disk(d) = &p.block.data {
                let s = p.off + in_piece;
                for ch in 0..self.channels {
                    d.touch(ch, p.block.len, s..s + n);
                }
            }
            pos += n;
            i += 1;
        }
    }

    /// Copy channel `ch` from frame `start` into `out`; frames past the end
    /// are zero-filled. Returns the number of real frames copied.
    pub fn read_channel(&self, ch: usize, start: usize, out: &mut [f32]) -> usize {
        let end = (start + out.len()).min(self.len);
        let real = end.saturating_sub(start);
        if real > 0 {
            let mut i = self.piece_at(start);
            let mut pos = start;
            while pos < end {
                let p = &self.pieces[i];
                let in_piece = pos - self.starts[i];
                let n = (p.len - in_piece).min(end - pos);
                let s = p.off + in_piece;
                let o = pos - start;
                out[o..o + n].copy_from_slice(&p.block.chan(ch)[s..s + n]);
                pos += n;
                i += 1;
            }
        }
        out[real..].fill(0.0);
        real
    }

    /// Build `len` frames of `channels`-channel audio, a chunk at a time:
    /// `fill(offset, out)` writes frames `offset..offset + out[0].len()`
    /// into `out` (one zeroed buffer per channel). Only a chunk is ever held
    /// outside the result, which goes into blocks as it's made.
    pub fn build(rate: u32, channels: usize, len: usize, mut fill: impl FnMut(usize, &mut [Vec<f32>])) -> Audio {
        let mut b = AudioBuilder::new(rate, channels);
        let mut bufs: Vec<Vec<f32>> = (0..channels).map(|_| Vec::with_capacity(CHUNK.min(len))).collect();
        let mut at = 0;
        while at < len {
            let n = CHUNK.min(len - at);
            for v in bufs.iter_mut() {
                v.clear();
                v.resize(n, 0.0);
            }
            fill(at, &mut bufs);
            let refs: Vec<&[f32]> = bufs.iter().map(Vec::as_slice).collect();
            b.push(&refs);
            at += n;
        }
        b.finish()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }
    pub fn channels(&self) -> usize {
        self.channels
    }
    /// Length in frames.
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn duration_secs(&self) -> f64 {
        self.len as f64 / self.rate as f64
    }

    fn reindex(&mut self) {
        self.pieces.retain(|p| p.len > 0);
        self.starts.clear();
        let mut pos = 0;
        for p in &self.pieces {
            self.starts.push(pos);
            pos += p.len;
        }
        self.len = pos;
    }

    /// Index of the piece containing `frame` (which must be `< len`).
    fn piece_at(&self, frame: usize) -> usize {
        match self.starts.binary_search(&frame) {
            Ok(i) => i,
            Err(i) => i - 1,
        }
    }

    /// Visit the frames in `range` as contiguous planar slices, in order.
    /// The callback receives the offset (relative to `range.start`) and one
    /// slice per channel.
    pub fn for_each_chunk(&self, range: Range<usize>, mut f: impl FnMut(usize, &[&[f32]])) {
        let range = range.start.min(self.len)..range.end.min(self.len);
        if range.is_empty() {
            return;
        }
        let mut refs: Vec<&[f32]> = Vec::with_capacity(self.channels);
        let mut i = self.piece_at(range.start);
        let mut pos = range.start;
        while pos < range.end {
            let p = &self.pieces[i];
            let in_piece = pos - self.starts[i];
            let n = (p.len - in_piece).min(range.end - pos);
            let s = p.off + in_piece;
            refs.clear();
            refs.extend((0..self.channels).map(|c| &p.block.chan(c)[s..s + n]));
            f(pos - range.start, &refs);
            pos += n;
            i += 1;
        }
    }

    /// Copy frames starting at `start` into `out` (one slice per channel, all
    /// the same length). Frames past the end are zero-filled. Returns the
    /// number of real frames copied. Allocation-free; safe on the audio thread.
    pub fn read(&self, start: usize, out: &mut [&mut [f32]]) -> usize {
        let want = out.first().map_or(0, |c| c.len());
        let end = (start + want).min(self.len);
        let real = end.saturating_sub(start);
        if real > 0 {
            let mut i = self.piece_at(start);
            let mut pos = start;
            while pos < end {
                let p = &self.pieces[i];
                let in_piece = pos - self.starts[i];
                let n = (p.len - in_piece).min(end - pos);
                let s = p.off + in_piece;
                let o = pos - start;
                for (ch, dst) in out.iter_mut().enumerate() {
                    let src = p.block.chan(ch.min(self.channels - 1));
                    dst[o..o + n].copy_from_slice(&src[s..s + n]);
                }
                pos += n;
                i += 1;
            }
        }
        for dst in out.iter_mut() {
            dst[real..].fill(0.0);
        }
        real
    }

    /// Single sample lookup. Slow-ish (binary search); for analysis, not loops.
    pub fn sample(&self, ch: usize, frame: usize) -> f32 {
        if frame >= self.len {
            return 0.0;
        }
        let i = self.piece_at(frame);
        let p = &self.pieces[i];
        p.block.chan(ch)[p.off + frame - self.starts[i]]
    }

    /// A copy (sharing storage) of `range`.
    pub fn slice(&self, range: Range<usize>) -> Audio {
        let range = range.start.min(self.len)..range.end.min(self.len);
        let mut out = Audio::empty(self.rate, self.channels);
        if range.is_empty() {
            return out;
        }
        let mut i = self.piece_at(range.start);
        let mut pos = range.start;
        while pos < range.end {
            let p = &self.pieces[i];
            let in_piece = pos - self.starts[i];
            let n = (p.len - in_piece).min(range.end - pos);
            out.pieces.push(Piece { block: p.block.clone(), off: p.off + in_piece, len: n });
            pos += n;
            i += 1;
        }
        out.reindex();
        out
    }

    /// Replace `range` with `with` (which must match rate and channel count).
    pub fn splice(&mut self, range: Range<usize>, with: &Audio) {
        assert_eq!(with.channels, self.channels, "splice: channel mismatch");
        let range = range.start.min(self.len)..range.end.min(self.len).max(range.start.min(self.len));
        let head = self.slice(0..range.start);
        let tail = self.slice(range.end..self.len);
        let mut pieces = head.pieces;
        pieces.extend(with.pieces.iter().cloned());
        pieces.extend(tail.pieces);
        self.pieces = pieces;
        self.reindex();
    }

    pub fn delete(&mut self, range: Range<usize>) {
        let empty = Audio::empty(self.rate, self.channels);
        self.splice(range, &empty);
    }

    pub fn insert(&mut self, at: usize, with: &Audio) {
        self.splice(at..at, with);
    }

    pub fn crop(&mut self, range: Range<usize>) {
        *self = self.slice(range);
    }

    /// Peak absolute sample value per channel over `range`.
    pub fn peak(&self, range: Range<usize>) -> Vec<f32> {
        let mut peaks = vec![0.0f32; self.channels];
        self.for_each_chunk(range, |_, chans| {
            for (p, c) in peaks.iter_mut().zip(chans) {
                *p = c.iter().fold(*p, |m, &s| m.max(s.abs()));
            }
        });
        peaks
    }

    /// RMS level per channel over `range`.
    pub fn rms(&self, range: Range<usize>) -> Vec<f32> {
        let mut sums = vec![0.0f64; self.channels];
        let mut n = 0usize;
        self.for_each_chunk(range, |_, chans| {
            n += chans[0].len();
            for (s, c) in sums.iter_mut().zip(chans) {
                *s += c.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>();
            }
        });
        sums.into_iter().map(|s| if n == 0 { 0.0 } else { (s / n as f64).sqrt() as f32 }).collect()
    }

    /// Convert to a different channel count. Mono→N duplicates; N→mono
    /// averages; otherwise channels are truncated or the last one repeated.
    pub fn with_channels(&self, channels: usize) -> Audio {
        if channels == self.channels {
            return self.clone();
        }
        let mut b = AudioBuilder::new(self.rate, channels);
        let mut scratch: Vec<Vec<f32>> = vec![Vec::new(); channels];
        self.for_each_chunk(0..self.len, |_, src| {
            let n = src[0].len();
            for (ch, dst) in scratch.iter_mut().enumerate() {
                dst.clear();
                if channels == 1 {
                    let k = 1.0 / src.len() as f32;
                    dst.extend((0..n).map(|i| src.iter().map(|c| c[i]).sum::<f32>() * k));
                } else {
                    dst.extend_from_slice(src[ch.min(src.len() - 1)]);
                }
            }
            let refs: Vec<&[f32]> = scratch.iter().map(Vec::as_slice).collect();
            b.push(&refs);
        });
        b.finish()
    }

    /// Resample to `rate` (windowed-sinc, good quality; used for pasting
    /// between documents of different rates and for the Resample effect).
    pub fn resampled(&self, rate: u32) -> Audio {
        if rate == self.rate || self.is_empty() {
            let mut a = self.clone();
            a.rate = rate;
            return a;
        }
        let ratio = rate as f64 / self.rate as f64;
        let out_len = (self.len as f64 * ratio).round() as usize;
        let src: Vec<Vec<f32>> = (0..self.channels)
            .map(|ch| {
                let mut v = Vec::with_capacity(self.len);
                self.for_each_chunk(0..self.len, |_, c| v.extend_from_slice(c[ch]));
                v
            })
            .collect();
        // Lanczos-windowed sinc, cutoff at the lower Nyquist.
        let cutoff = ratio.min(1.0);
        let half = 16.0 / cutoff;
        Audio::build(rate, self.channels, out_len, |off, out| {
            for (s, o) in src.iter().zip(out.iter_mut()) {
                for (k, y) in o.iter_mut().enumerate() {
                    let t = (off + k) as f64 / ratio;
                    let lo = (t - half).floor().max(0.0) as usize;
                    let hi = ((t + half).ceil() as usize).min(s.len().saturating_sub(1));
                    let mut acc = 0.0f64;
                    let mut wsum = 0.0f64;
                    for (j, &x) in s.iter().enumerate().take(hi + 1).skip(lo) {
                        let d = (j as f64 - t) * cutoff;
                        let w = sinc(d) * sinc(d / 16.0);
                        acc += x as f64 * w;
                        wsum += w;
                    }
                    *y = if wsum.abs() > 1e-9 { (acc / wsum) as f32 } else { 0.0 };
                }
            }
        })
    }

    /// Change the nominal rate without touching samples (changes pitch/speed).
    pub fn set_rate_raw(&mut self, rate: u32) {
        self.rate = rate;
    }
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

/// Incrementally builds an [`Audio`] from arbitrary-sized planar chunks.
pub struct AudioBuilder {
    audio: Audio,
    pending: Vec<Vec<f32>>,
}

impl AudioBuilder {
    pub fn new(rate: u32, channels: usize) -> Self {
        Self {
            audio: Audio::empty(rate, channels),
            pending: (0..channels).map(|_| Vec::with_capacity(BLOCK_FRAMES)).collect(),
        }
    }

    pub fn channels(&self) -> usize {
        self.audio.channels
    }

    /// Append planar data (one slice per channel, equal lengths).
    pub fn push(&mut self, chans: &[&[f32]]) {
        let n = chans.first().map_or(0, |c| c.len());
        let mut done = 0;
        while done < n {
            let room = BLOCK_FRAMES - self.pending[0].len();
            let take = room.min(n - done);
            for (dst, src) in self.pending.iter_mut().zip(chans) {
                dst.extend_from_slice(&src[done..done + take]);
            }
            done += take;
            if self.pending[0].len() == BLOCK_FRAMES {
                self.flush();
            }
        }
    }

    /// Append interleaved data.
    pub fn push_interleaved(&mut self, data: &[f32]) {
        let ch = self.audio.channels;
        for frame in data.chunks_exact(ch) {
            for (dst, &s) in self.pending.iter_mut().zip(frame) {
                dst.push(s);
            }
            if self.pending[0].len() == BLOCK_FRAMES {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        if self.pending[0].is_empty() {
            return;
        }
        if storage::disk_cache_on() {
            // Written out (or copied, if it's small): keep the buffers.
            let refs: Vec<&[f32]> = self.pending.iter().map(Vec::as_slice).collect();
            let block = Block::from_slices(&refs);
            self.audio.push_block(Arc::new(block));
            self.pending.iter_mut().for_each(Vec::clear);
            return;
        }
        let chans = std::mem::replace(
            &mut self.pending,
            (0..self.audio.channels).map(|_| Vec::with_capacity(BLOCK_FRAMES)).collect(),
        );
        self.audio.push_block(Arc::new(Block::new(chans)));
    }

    pub fn finish(mut self) -> Audio {
        if !self.pending[0].is_empty() {
            let chans = std::mem::take(&mut self.pending);
            self.audio.push_block(Arc::new(Block::new(chans)));
        }
        self.audio
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(n: usize) -> Audio {
        let l: Vec<f32> = (0..n).map(|i| i as f32).collect();
        let r: Vec<f32> = (0..n).map(|i| -(i as f32)).collect();
        Audio::from_planar(44100, vec![l, r])
    }

    fn collect(a: &Audio, ch: usize) -> Vec<f32> {
        let mut v = Vec::new();
        a.for_each_chunk(0..a.len(), |_, c| v.extend_from_slice(c[ch]));
        v
    }

    #[test]
    fn splice_delete_insert() {
        let mut a = ramp(10);
        let cut = a.slice(2..5);
        a.delete(2..5);
        assert_eq!(collect(&a, 0), vec![0., 1., 5., 6., 7., 8., 9.]);
        a.insert(0, &cut);
        assert_eq!(collect(&a, 0), vec![2., 3., 4., 0., 1., 5., 6., 7., 8., 9.]);
        assert_eq!(collect(&a, 1)[0], -2.0);
        a.crop(3..5);
        assert_eq!(collect(&a, 0), vec![0., 1.]);
    }

    #[test]
    fn read_across_pieces_and_past_end() {
        let mut a = ramp(6);
        let b = ramp(3);
        a.insert(3, &b);
        let mut l = vec![9.0; 5];
        let mut r = vec![9.0; 5];
        let n = a.read(6, &mut [&mut l, &mut r]);
        assert_eq!(n, 3);
        assert_eq!(l, vec![3., 4., 5., 0., 0.]);
    }

    #[test]
    fn multi_block_build() {
        let n = BLOCK_FRAMES * 2 + 17;
        let a = Audio::from_planar(48000, vec![(0..n).map(|i| (i % 100) as f32).collect()]);
        assert_eq!(a.len(), n);
        assert_eq!(a.sample(0, BLOCK_FRAMES + 5), ((BLOCK_FRAMES + 5) % 100) as f32);
        let s = Audio::silence(48000, 2, n);
        assert_eq!(s.len(), n);
        assert_eq!(s.peak(0..n), vec![0.0, 0.0]);
    }

    #[test]
    fn channel_conversion() {
        let a = ramp(4);
        let m = a.with_channels(1);
        assert_eq!(collect(&m, 0), vec![0.0; 4]);
        let s = m.with_channels(2);
        assert_eq!(s.channels(), 2);
    }

    #[test]
    fn resample_length() {
        let a = Audio::silence(44100, 1, 44100);
        assert_eq!(a.resampled(48000).len(), 48000);
    }
}
