//! Playback engine.
//!
//! The UI thread talks to the audio callback through a wait-free command
//! queue ([`rtrb`]); the callback never locks or allocates. Anything the
//! callback lets go of (old audio snapshots, replaced effect processors) is
//! shipped back through a second queue and dropped on the UI thread in
//! [`Engine::poll`].
//!
//! Signal path inside the callback:
//!
//! ```text
//! Audio snapshot ──► fetch (source rate, forward, loops) ──► Processor (preview)
//!                ──► FIFO ──► cubic resampler (speed × src/device ratio) ──► device
//! ```
//!
//! Rewind scanning bypasses the FIFO/processor and reads backwards directly.
//!
//! Audio kept in the disk cache (`fastedit_core::storage`) is memory-mapped,
//! so a read of a page the OS has dropped from RAM would wait for the disk,
//! on the audio thread. To keep that off the audio thread, a prefetch
//! thread reads a few seconds ahead of (and a little behind) the playback
//! position every 20 ms, scaled by the scan speed, and `play` / `seek`
//! bring the first quarter second in on the UI thread before starting.
//! Audio in RAM is skipped.
//!
//! Backends come from cpal: WASAPI shared mode on Windows, CoreAudio on
//! macOS, native PipeWire on Linux (falling back to ALSA if PipeWire is not
//! running).

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use fastedit_core::{Audio, ChannelMask};
use fastedit_dsp::Processor;

/// How channels outside the channel selection sound during playback.
/// Effect previews always leave them unprocessed, as applying would.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelPlayback {
    /// Play every channel as it is.
    #[default]
    All,
    /// Silence the unselected channels (GoldWave's default).
    MuteUnselected,
    /// Play the selected channels alone, mixed into every speaker.
    Solo,
}

/// Apply `mode` to one block of source frames (`mask` already normalized;
/// nothing to do when every channel is selected).
fn apply_channel_mode(bufs: &mut [&mut [f32]], mask: ChannelMask, mode: ChannelPlayback) {
    let nch = bufs.len();
    if mask.is_all(nch) {
        return;
    }
    match mode {
        ChannelPlayback::All => {}
        ChannelPlayback::MuteUnselected => {
            for (c, b) in bufs.iter_mut().enumerate() {
                if !mask.contains(c) {
                    b.fill(0.0);
                }
            }
        }
        ChannelPlayback::Solo => {
            let n = bufs.first().map_or(0, |b| b.len());
            let k = (0..nch).filter(|&c| mask.contains(c)).count().max(1) as f32;
            for i in 0..n {
                let v = (0..nch).filter(|&c| mask.contains(c)).map(|c| bufs[c][i]).sum::<f32>() / k;
                for b in bufs.iter_mut() {
                    b[i] = v;
                }
            }
        }
    }
}

pub const MAX_PARAMS: usize = 16;
const FETCH: usize = 256;
const FIFO_CAP: usize = 1 << 15;
const MAX_CH: usize = 32;
/// Fastest scan speed the reverse reader sizes its buffer for.
const MAX_SCAN_SPEED: usize = 16;
/// Disk-cached audio is read this far ahead of playback (times the speed
/// when scanning faster), and half a second behind (as far behind as ahead
/// when playing backwards).
const PREFETCH_AHEAD_SECS: f64 = 2.0;
const PREFETCH_EVERY: Duration = Duration::from_millis(20);
/// `play` and `seek` bring this much in before playback starts.
const PREFETCH_START_SECS: f64 = 0.25;

/// What the prefetch thread reads ahead in: the source, if any of it is in
/// the disk cache, and the speed the UI last asked for.
struct Prefetch {
    audio: Mutex<Option<Arc<Audio>>>,
    speed: AtomicU64,
}

/// The prefetch thread: see the module docs. Ends when the engine goes.
fn prefetch_loop(prefetch: Weak<Prefetch>, shared: Arc<Shared>) {
    loop {
        let Some(p) = prefetch.upgrade() else { return };
        let audio = p.audio.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let speed = f64::from_bits(p.speed.load(Ordering::Relaxed));
        drop(p);
        if let Some(a) = audio {
            let pos = shared.pos.load(Ordering::Relaxed) as usize;
            let rate = a.rate() as f64;
            let ahead = (rate * PREFETCH_AHEAD_SECS * speed.abs().max(1.0)) as usize;
            let behind = if speed < 0.0 { ahead } else { (rate * 0.5) as usize };
            a.prefetch(pos.saturating_sub(behind)..pos.saturating_add(ahead));
        }
        std::thread::park_timeout(PREFETCH_EVERY);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Stopped = 0,
    Playing = 1,
    Paused = 2,
}

enum Cmd {
    Source(Arc<Audio>),
    Play { from: usize, region: Range<usize>, looping: bool },
    Region(Range<usize>),
    Stop,
    Pause(bool),
    Seek(usize),
    Speed(f64),
    Processor(Option<Box<dyn Processor>>),
    Params([f32; MAX_PARAMS]),
    Channels(ChannelMask, ChannelPlayback),
}

enum Garbage {
    #[allow(dead_code)] // held only so it is dropped off the audio thread
    Audio(Arc<Audio>),
    #[allow(dead_code)]
    Proc(Box<dyn Processor>),
}

struct Shared {
    /// Current playback position, in source frames.
    pos: AtomicU64,
    state: AtomicU8,
    /// Set by the callback when playback reaches the end of its region.
    finished: AtomicBool,
    device_error: AtomicBool,
    /// The callback panicked (a bug); playback was stopped.
    fault: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Shared {
            pos: AtomicU64::new(0),
            state: AtomicU8::new(State::Stopped as u8),
            finished: AtomicBool::new(false),
            device_error: AtomicBool::new(false),
            fault: AtomicBool::new(false),
        }
    }
}

/// Which audio system, device and buffer size to use. `None` means the
/// system default. IDs are cpal's stable string forms, safe to persist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceConfig {
    pub host: Option<String>,
    pub device: Option<String>,
    /// Buffer size in milliseconds (0 = the device's default period).
    pub buffer_ms: u32,
}

/// `(id, display name)` of each audio system available on this machine.
pub fn hosts() -> Vec<(String, String)> {
    cpal::available_hosts().into_iter().map(|h| (h.to_string(), h.name().to_string())).collect()
}

/// `(id, display name)` of each output device on `host` (default host if `None`).
pub fn output_devices(host: Option<&str>) -> Vec<(String, String)> {
    let Some(host) = open_host(host) else { return Vec::new() };
    let Ok(devs) = host.output_devices() else { return Vec::new() };
    devs.filter_map(|d| {
        let id = d.id().ok()?.to_string();
        let name = d.description().map(|n| n.to_string()).unwrap_or_else(|_| id.clone());
        Some((id, name))
    })
    .collect()
}

fn open_host(id: Option<&str>) -> Option<cpal::Host> {
    match id.and_then(|s| s.parse::<cpal::HostId>().ok()) {
        Some(h) => cpal::host_from_id(h).ok(),
        None => Some(cpal::default_host()),
    }
}

/// Owned by the UI thread.
pub struct Engine {
    stream: Option<cpal::Stream>,
    tx: rtrb::Producer<Cmd>,
    garbage: rtrb::Consumer<Garbage>,
    shared: Arc<Shared>,
    pub device_name: String,
    pub device_rate: u32,
    pub device_channels: usize,
    /// Actual buffer size in frames, if the device reports a fixed one.
    pub buffer_frames: Option<u32>,
    /// True if the configured device was missing and the default was used.
    pub used_fallback: bool,
    config: DeviceConfig,
    /// Kept so the stream can be rebuilt after a device change.
    source: Option<Arc<Audio>>,
    prefetch: Arc<Prefetch>,
    prefetcher: Option<std::thread::Thread>,
}

impl Engine {
    /// Open the configured output device (falling back to the default one).
    pub fn new(config: DeviceConfig) -> Result<Self, String> {
        let shared = Arc::new(Shared::new());
        let (tx, rx) = rtrb::RingBuffer::new(256);
        let (gtx, grx) = rtrb::RingBuffer::new(256);
        let prefetch = Arc::new(Prefetch { audio: Mutex::new(None), speed: AtomicU64::new(1f64.to_bits()) });
        let prefetcher = {
            let (weak, shared) = (Arc::downgrade(&prefetch), shared.clone());
            std::thread::Builder::new()
                .name("fastedit-prefetch".into())
                .spawn(move || prefetch_loop(weak, shared))
                .ok()
                .map(|h| h.thread().clone())
        };
        let mut e = Engine {
            stream: None,
            tx,
            garbage: grx,
            shared,
            device_name: String::new(),
            device_rate: 0,
            device_channels: 0,
            buffer_frames: None,
            used_fallback: false,
            config,
            source: None,
            prefetch,
            prefetcher,
        };
        e.open(rx, gtx)?;
        Ok(e)
    }

    /// Bring the start of what's about to play into RAM if it's in the disk
    /// cache, and wake the prefetch thread to read on from there.
    fn prefetch_from(&self, frame: usize) {
        if let Some(a) = self.prefetch.audio.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            a.prefetch(frame..frame + (a.rate() as f64 * PREFETCH_START_SECS) as usize);
        }
        if let Some(t) = &self.prefetcher {
            t.unpark();
        }
    }

    pub fn config(&self) -> &DeviceConfig {
        &self.config
    }

    fn open(&mut self, rx: rtrb::Consumer<Cmd>, gtx: rtrb::Producer<Garbage>) -> Result<(), String> {
        let host = open_host(self.config.host.as_deref()).unwrap_or_else(cpal::default_host);
        let wanted = self
            .config
            .device
            .as_deref()
            .and_then(|s| s.parse::<cpal::DeviceId>().ok())
            .and_then(|id| host.device_by_id(&id));
        self.used_fallback = self.config.device.is_some() && wanted.is_none();
        let device = match wanted {
            Some(d) => d,
            None => host.default_output_device().ok_or("No audio output device found")?,
        };
        let config = device.default_output_config().map_err(|e| e.to_string())?;
        self.device_name = device.description().map(|d| d.to_string()).unwrap_or_else(|_| "Default device".into());
        self.device_rate = config.sample_rate();
        self.device_channels = config.channels() as usize;
        let mut cb = Callback::new(rx, gtx, self.shared.clone(), self.device_rate, self.device_channels);
        if let Some(src) = &self.source {
            cb.audio = Some(src.clone());
        }
        let mut stream_config = config.config();
        // A fixed buffer only if asked for and the device reports a range to
        // clamp it into; otherwise the device default (WASAPI's engine period).
        self.buffer_frames = None;
        if self.config.buffer_ms > 0
            && let cpal::SupportedBufferSize::Range { min, max } = *config.buffer_size()
        {
            let frames = (self.config.buffer_ms as u64 * self.device_rate as u64 / 1000) as u32;
            let frames = frames.clamp(min, max);
            stream_config.buffer_size = cpal::BufferSize::Fixed(frames);
            self.buffer_frames = Some(frames);
        }
        let shared = self.shared.clone();
        let err = move |_e: cpal::Error| shared.device_error.store(true, Ordering::Relaxed);
        macro_rules! build {
            ($t:ty) => {
                device.build_output_stream::<$t, _, _>(
                    stream_config,
                    move |out: &mut [$t], _| {
                        // A bug in the callback must never take the whole app down:
                        // go silent, stop, and let the UI report it.
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb.render(out)));
                        if r.is_err() {
                            out.fill(<$t as cpal::Sample>::EQUILIBRIUM);
                            cb.playing = false;
                            cb.shared.state.store(State::Stopped as u8, Ordering::Relaxed);
                            cb.shared.fault.store(true, Ordering::Relaxed);
                        }
                    },
                    err,
                    None,
                )
            };
        }
        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => build!(f32),
            cpal::SampleFormat::I16 => build!(i16),
            cpal::SampleFormat::I32 => build!(i32),
            cpal::SampleFormat::U16 => build!(u16),
            cpal::SampleFormat::F64 => build!(f64),
            other => return Err(format!("Unsupported device sample format {other:?}")),
        }
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        self.stream = Some(stream);
        Ok(())
    }

    /// Switch to a different device configuration. Playback stops.
    pub fn reconfigure(&mut self, config: DeviceConfig) -> Result<(), String> {
        self.config = config;
        self.reopen()
    }

    /// Reopen with the current configuration (after an error or a device
    /// change). Playback stops.
    pub fn reopen(&mut self) -> Result<(), String> {
        self.stream = None;
        let (tx, rx) = rtrb::RingBuffer::new(256);
        let (gtx, grx) = rtrb::RingBuffer::new(256);
        self.tx = tx;
        self.garbage = grx;
        self.shared.state.store(State::Stopped as u8, Ordering::Relaxed);
        self.shared.device_error.store(false, Ordering::Relaxed);
        self.open(rx, gtx)
    }

    fn send(&mut self, cmd: Cmd) {
        // The queue is drained every callback (~10 ms); it only fills if the
        // device has stalled, in which case dropping the command is harmless.
        let _ = self.tx.push(cmd);
    }

    /// Hand the engine the current document audio. Call after every edit.
    pub fn set_source(&mut self, audio: Arc<Audio>) {
        self.source = Some(audio.clone());
        // Only disk-cached audio needs reading ahead.
        let disk = audio.on_disk().then(|| audio.clone());
        *self.prefetch.audio.lock().unwrap_or_else(|e| e.into_inner()) = disk;
        self.prefetch_from(self.position());
        self.send(Cmd::Source(audio));
    }

    /// Play `region`, starting at `from` (clamped into the region).
    pub fn play(&mut self, from: usize, region: Range<usize>, looping: bool) {
        // (Playing starts at normal speed.)
        self.prefetch.speed.store(1f64.to_bits(), Ordering::Relaxed);
        self.prefetch_from(from);
        self.shared.finished.store(false, Ordering::Relaxed);
        self.shared.pos.store(from as u64, Ordering::Relaxed);
        self.shared.state.store(State::Playing as u8, Ordering::Relaxed);
        self.send(Cmd::Play { from, region, looping });
    }

    /// Change the play region while playing (the markers moved). If the
    /// playback position is now before the region it jumps to the new start;
    /// past the end it loops back or finishes. Otherwise playback carries on
    /// uninterrupted and simply ends or loops at the new bounds.
    pub fn set_region(&mut self, region: Range<usize>) {
        self.send(Cmd::Region(region));
    }

    pub fn stop(&mut self) {
        self.shared.state.store(State::Stopped as u8, Ordering::Relaxed);
        self.send(Cmd::Stop);
    }

    pub fn set_paused(&mut self, paused: bool) {
        let s = if paused { State::Paused } else { State::Playing };
        self.shared.state.store(s as u8, Ordering::Relaxed);
        self.send(Cmd::Pause(paused));
    }

    pub fn seek(&mut self, frame: usize) {
        self.prefetch_from(frame);
        self.shared.pos.store(frame as u64, Ordering::Relaxed);
        self.send(Cmd::Seek(frame));
    }

    /// Playback speed multiplier; negative plays backwards (rewind scan).
    pub fn set_speed(&mut self, speed: f64) {
        self.prefetch.speed.store(speed.to_bits(), Ordering::Relaxed);
        self.send(Cmd::Speed(speed));
    }

    /// Install (or remove) a realtime effect processor for preview.
    pub fn set_processor(&mut self, p: Option<Box<dyn Processor>>) {
        self.send(Cmd::Processor(p));
    }

    /// The channel selection: an effect preview processes only these
    /// channels, and `mode` says how the others are heard.
    pub fn set_channels(&mut self, mask: ChannelMask, mode: ChannelPlayback) {
        self.send(Cmd::Channels(mask, mode));
    }

    pub fn set_params(&mut self, params: &[f32]) {
        let mut a = [0.0; MAX_PARAMS];
        for (d, s) in a.iter_mut().zip(params) {
            *d = *s;
        }
        self.send(Cmd::Params(a));
    }

    pub fn state(&self) -> State {
        match self.shared.state.load(Ordering::Relaxed) {
            1 => State::Playing,
            2 => State::Paused,
            _ => State::Stopped,
        }
    }

    /// Length in frames of the audio the engine is playing from.
    pub fn source_len(&self) -> usize {
        self.source.as_ref().map_or(0, |a| a.len())
    }

    pub fn position(&self) -> usize {
        self.shared.pos.load(Ordering::Relaxed) as usize
    }

    /// Call regularly on the UI thread. Frees retired objects; returns events.
    pub fn poll(&mut self) -> PollEvents {
        while let Ok(g) = self.garbage.pop() {
            drop(g);
        }
        PollEvents {
            finished: self.shared.finished.swap(false, Ordering::Relaxed),
            device_error: self.shared.device_error.load(Ordering::Relaxed),
            fault: self.shared.fault.swap(false, Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PollEvents {
    /// Playback reached the end of its region since the last poll.
    pub finished: bool,
    /// The device failed; call [`Engine::reopen`].
    pub device_error: bool,
    /// Playback hit an internal error and was stopped.
    pub fault: bool,
}

/// State owned by the audio thread.
struct Callback {
    rx: rtrb::Consumer<Cmd>,
    gtx: rtrb::Producer<Garbage>,
    shared: Arc<Shared>,
    dev_rate: f64,
    dev_ch: usize,
    audio: Option<Arc<Audio>>,
    proc: Option<Box<dyn Processor>>,
    params: Option<[f32; MAX_PARAMS]>,
    playing: bool,
    paused: bool,
    region: Range<usize>,
    looping: bool,
    speed: f64,
    /// Next source frame the fetch stage will read.
    src_next: usize,
    /// Fetch stage has hit the end of a non-looping region.
    src_done: bool,
    /// Planar FIFO of processed source frames, plus each frame's source index.
    fifo: Vec<Vec<f32>>,
    fifo_src: Vec<usize>,
    /// Fractional read position into the FIFO.
    rp: f64,
    /// Backwards scan position (source frames), used when speed < 0.
    rev_pos: f64,
    scratch: Vec<Vec<f32>>,
    /// Channel selection and how unselected channels play.
    chans: ChannelMask,
    chan_mode: ChannelPlayback,
    /// Unselected channels' dry audio, put back after a preview processor.
    dry: Vec<Vec<f32>>,
}

impl Callback {
    fn new(rx: rtrb::Consumer<Cmd>, gtx: rtrb::Producer<Garbage>, shared: Arc<Shared>, rate: u32, ch: usize) -> Self {
        Self {
            rx,
            gtx,
            shared,
            dev_rate: rate as f64,
            dev_ch: ch,
            audio: None,
            proc: None,
            params: None,
            playing: false,
            paused: false,
            region: 0..0,
            looping: false,
            speed: 1.0,
            src_next: 0,
            src_done: false,
            fifo: (0..MAX_CH).map(|_| Vec::with_capacity(FIFO_CAP)).collect(),
            fifo_src: Vec::with_capacity(FIFO_CAP),
            rp: 0.0,
            rev_pos: 0.0,
            // Reverse scanning reads up to |speed| × FETCH frames per chunk.
            scratch: (0..MAX_CH).map(|_| vec![0.0; FETCH * (MAX_SCAN_SPEED + 1)]).collect(),
            chans: ChannelMask::ALL,
            chan_mode: ChannelPlayback::All,
            dry: (0..MAX_CH).map(|_| vec![0.0; FETCH]).collect(),
        }
    }

    fn retire(&mut self, g: Garbage) {
        // If the queue is full we have to drop here; rare and only costs a free().
        let _ = self.gtx.push(g);
    }

    fn reset_fifo(&mut self, at: usize) {
        for c in self.fifo.iter_mut() {
            c.clear();
        }
        self.fifo_src.clear();
        self.rp = 0.0;
        self.src_next = at;
        self.src_done = false;
        self.rev_pos = at as f64;
    }

    fn commands(&mut self) {
        while let Ok(cmd) = self.rx.pop() {
            match cmd {
                Cmd::Source(a) => {
                    if let Some(old) = self.audio.replace(a) {
                        self.retire(Garbage::Audio(old));
                    }
                    // Keep playing from the same place in the new snapshot.
                    let pos = self.current_src();
                    let len = self.audio.as_ref().map_or(0, |a| a.len());
                    self.region.end = self.region.end.min(len);
                    self.region.start = self.region.start.min(self.region.end);
                    self.reset_fifo(pos.min(len));
                }
                Cmd::Play { from, region, looping } => {
                    let len = self.audio.as_ref().map_or(0, |a| a.len());
                    let end = region.end.min(len);
                    let start = region.start.min(end);
                    self.region = start..end;
                    self.looping = looping;
                    self.playing = true;
                    self.paused = false;
                    self.speed = 1.0;
                    // `from` may be the very end (the cursor after End):
                    // rewinding from there must go back from it, not jump to
                    // the start. Playing forward from it just finishes.
                    let from = if from >= start && from <= end { from } else { start };
                    self.reset_fifo(from);
                    if let Some(p) = self.proc.as_mut() {
                        p.reset();
                    }
                }
                Cmd::Region(region) => {
                    let len = self.audio.as_ref().map_or(0, |a| a.len());
                    let end = region.end.min(len);
                    let start = region.start.min(end);
                    let pos = self.current_src();
                    self.region = start..end;
                    if self.speed < 0.0 {
                        // Reverse scanning ignores the region until it ends.
                    } else if pos < start {
                        self.reset_fifo(start);
                    } else if pos >= end {
                        // Looping wraps to the new start; otherwise the fetch
                        // stage finds nothing left and playback finishes.
                        self.reset_fifo(if self.looping { start } else { end });
                    } else if self.src_next > end || self.fifo_src.iter().skip(self.rp as usize).any(|&s| s < start) {
                        // The few frames already buffered ahead run past the
                        // new end (or wrapped to the old start): refetch from
                        // here so the new bounds take effect at once.
                        self.reset_fifo(pos);
                    }
                }
                Cmd::Stop => {
                    self.playing = false;
                }
                Cmd::Pause(p) => self.paused = p,
                Cmd::Seek(f) => {
                    let len = self.audio.as_ref().map_or(0, |a| a.len());
                    // Seeking outside the play region widens it to the file.
                    if f < self.region.start || f >= self.region.end {
                        self.region = 0..len;
                    }
                    self.reset_fifo(f.min(len));
                }
                Cmd::Speed(s) => {
                    let was_reverse = self.speed < 0.0;
                    let pos = self.current_src();
                    self.speed = s.clamp(-(MAX_SCAN_SPEED as f64), MAX_SCAN_SPEED as f64);
                    if was_reverse != (s < 0.0) {
                        // Scanning may have left the play region; widen it.
                        if pos < self.region.start || pos >= self.region.end {
                            self.region = 0..self.audio.as_ref().map_or(0, |a| a.len());
                        }
                        self.reset_fifo(pos);
                    }
                }
                Cmd::Processor(p) => {
                    let old = std::mem::replace(&mut self.proc, p);
                    if let Some(mut old) = old {
                        // Plugins must leave their processing state here,
                        // on the audio thread, before going back to the UI.
                        old.stop();
                        self.retire(Garbage::Proc(old));
                    }
                    if let (Some(p), Some(params)) = (self.proc.as_mut(), self.params.as_ref()) {
                        p.set_params(params);
                    }
                }
                Cmd::Params(a) => {
                    self.params = Some(a);
                    if let Some(p) = self.proc.as_mut() {
                        p.set_params(&a);
                    }
                }
                Cmd::Channels(mask, mode) => {
                    if (mask, mode) != (self.chans, self.chan_mode) {
                        self.chans = mask;
                        self.chan_mode = mode;
                        // Heard at once, not after what's already buffered.
                        if self.speed >= 0.0 {
                            let pos = self.current_src();
                            self.reset_fifo(pos);
                        }
                    }
                }
            }
        }
    }

    /// Source frame currently being heard.
    fn current_src(&self) -> usize {
        if self.speed < 0.0 {
            return self.rev_pos.max(0.0) as usize;
        }
        let i = self.rp as usize;
        self.fifo_src.get(i).copied().unwrap_or(self.src_next)
    }

    /// Fetch, process and append one block of source frames to the FIFO.
    /// Returns false when nothing more is available.
    fn fetch(&mut self) -> bool {
        let Some(audio) = self.audio.as_ref() else { return false };
        if self.src_done {
            return false;
        }
        let nch = audio.channels().min(MAX_CH);
        if self.src_next >= self.region.end {
            if self.looping && !self.region.is_empty() {
                self.src_next = self.region.start;
            } else {
                self.src_done = true;
                return false;
            }
        }
        let n = FETCH.min(self.region.end - self.src_next);
        let start = self.src_next;
        {
            let mut bufs: [&mut [f32]; MAX_CH] = Default::default();
            for (b, s) in bufs.iter_mut().zip(self.scratch.iter_mut()).take(nch) {
                *b = &mut s[..n];
            }
            let bufs = &mut bufs[..nch];
            audio.read(start, bufs);
            let mask = self.chans.normalized(nch);
            let partial = !mask.is_all(nch);
            if let Some(p) = self.proc.as_mut() {
                // A preview processes only the selected channels, as
                // applying the effect would.
                if partial {
                    for (c, b) in bufs.iter().enumerate().filter(|(c, _)| !mask.contains(*c)) {
                        self.dry[c][..n].copy_from_slice(b);
                    }
                }
                p.process(start.saturating_sub(self.region.start) as u64, bufs);
                if partial {
                    for (c, b) in bufs.iter_mut().enumerate().filter(|(c, _)| !mask.contains(*c)) {
                        b.copy_from_slice(&self.dry[c][..n]);
                    }
                }
            }
            apply_channel_mode(bufs, mask, self.chan_mode);
        }
        for ch in 0..nch {
            self.fifo[ch].extend_from_slice(&self.scratch[ch][..n]);
        }
        self.fifo_src.extend(start..start + n);
        self.src_next = start + n;
        true
    }

    fn compact(&mut self) {
        // Fast scanning can push the read position past the buffered end, so
        // never drop more than is buffered.
        let drop_n = (self.rp as usize).saturating_sub(2).min(self.fifo_src.len());
        if drop_n > FIFO_CAP / 4 {
            // Only channels the source actually has hold data; the rest are
            // empty and must not be drained past their length.
            for c in self.fifo.iter_mut().filter(|c| !c.is_empty()) {
                c.drain(..drop_n);
            }
            self.fifo_src.drain(..drop_n);
            self.rp -= drop_n as f64;
        }
    }

    fn render<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T]) {
        self.commands();
        let silence = T::from_sample(0.0f32);
        let dev_ch = self.dev_ch;
        let frames = out.len() / dev_ch;
        let active = self.playing && !self.paused && self.audio.is_some();
        if !active {
            out.fill(silence);
            return;
        }
        let audio = self.audio.clone().unwrap();
        let nch = audio.channels().min(MAX_CH);
        let src_rate = audio.rate() as f64;
        let step = self.speed * src_rate / self.dev_rate;

        if step < 0.0 {
            self.render_reverse(out, &audio, -step);
            return;
        }

        for f in 0..frames {
            let i = self.rp as usize;
            // Make sure i-1..=i+2 are available.
            while self.fifo_src.len() < i + 3 && self.fifo_src.len() + FETCH <= FIFO_CAP {
                if !self.fetch() {
                    break;
                }
            }
            let len = self.fifo_src.len();
            if i >= len {
                // Ran out: end of a non-looping region.
                for s in &mut out[f * dev_ch..] {
                    *s = silence;
                }
                self.playing = false;
                self.shared.pos.store(self.region.end as u64, Ordering::Relaxed);
                self.shared.state.store(State::Stopped as u8, Ordering::Relaxed);
                self.shared.finished.store(true, Ordering::Relaxed);
                return;
            }
            let t = (self.rp - i as f64) as f32;
            let at = |c: &Vec<f32>, k: isize| c[(k.max(0) as usize).min(len - 1)];
            let ii = i as isize;
            let frame = &mut out[f * dev_ch..(f + 1) * dev_ch];
            for (d, slot) in frame.iter_mut().enumerate() {
                let sc = if nch == 1 {
                    0
                } else if d < nch {
                    d
                } else {
                    *slot = silence;
                    continue;
                };
                let c = &self.fifo[sc];
                let v = hermite(at(c, ii - 1), at(c, ii), at(c, ii + 1), at(c, ii + 2), t);
                *slot = T::from_sample(v);
            }
            self.rp += step;
        }
        self.shared.pos.store(self.current_src() as u64, Ordering::Relaxed);
        self.compact();
    }

    fn render_reverse<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T], audio: &Audio, step: f64) {
        let silence = T::from_sample(0.0f32);
        let dev_ch = self.dev_ch;
        let nch = audio.channels().min(MAX_CH);
        let frames = out.len() / dev_ch;
        let mut f = 0;
        while f < frames {
            let n = (frames - f).min(FETCH);
            let hi = self.rev_pos.floor() as isize + 2;
            let lo = (self.rev_pos - step * n as f64).floor() as isize - 2;
            if hi <= 0 {
                for s in &mut out[f * dev_ch..] {
                    *s = silence;
                }
                self.rev_pos = 0.0;
                break;
            }
            let lo_c = lo.max(0) as usize;
            let span = ((hi as usize).saturating_sub(lo_c) + 1).min(self.scratch[0].len());
            {
                let mut bufs: [&mut [f32]; MAX_CH] = Default::default();
                for (b, s) in bufs.iter_mut().zip(self.scratch.iter_mut()).take(nch) {
                    *b = &mut s[..span];
                }
                audio.read(lo_c, &mut bufs[..nch]);
                apply_channel_mode(&mut bufs[..nch], self.chans.normalized(nch), self.chan_mode);
            }
            for k in 0..n {
                let p = self.rev_pos - lo_c as f64;
                let i = p.floor() as isize;
                let t = (p - i as f64) as f32;
                let at = |c: &Vec<f32>, j: isize| c[(j.max(0) as usize).min(span - 1)];
                let frame = &mut out[(f + k) * dev_ch..(f + k + 1) * dev_ch];
                for (d, slot) in frame.iter_mut().enumerate() {
                    let sc = if nch == 1 { 0 } else { d };
                    if sc >= nch {
                        *slot = silence;
                        continue;
                    }
                    let c = &self.scratch[sc];
                    *slot = T::from_sample(hermite(at(c, i - 1), at(c, i), at(c, i + 1), at(c, i + 2), t));
                }
                self.rev_pos = (self.rev_pos - step).max(0.0);
            }
            f += n;
        }
        self.shared.pos.store(self.rev_pos as u64, Ordering::Relaxed);
    }
}

/// 4-point, 3rd-order Hermite interpolation.
#[inline]
fn hermite(xm1: f32, x0: f32, x1: f32, x2: f32, t: f32) -> f32 {
    let c = (x1 - xm1) * 0.5;
    let v = x0 - x1;
    let w = c + v;
    let a = w + v + (x2 - x0) * 0.5;
    let b = w + a;
    ((a * t - b) * t + c) * t + x0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cb(audio: Audio, dev_rate: u32) -> (Callback, rtrb::Producer<Cmd>) {
        let (tx, rx) = rtrb::RingBuffer::new(64);
        let (gtx, _grx) = rtrb::RingBuffer::new(64);
        let mut c = Callback::new(rx, gtx, Arc::new(Shared::new()), dev_rate, 2);
        c.audio = Some(Arc::new(audio));
        (c, tx)
    }

    /// Render device-sized buffers until playback finishes (or `max` buffers).
    /// Returns the number of buffers rendered.
    fn run(c: &mut Callback, frames: usize, max: usize) -> usize {
        let mut out = vec![0.0f32; 2 * frames];
        for i in 0..max {
            c.render(&mut out);
            if c.shared.finished.load(Ordering::Relaxed) {
                return i + 1;
            }
        }
        max
    }

    /// Regression: the FIFO trim drained empty channel slots and panicked
    /// after ~8k frames, killing playback a fraction of a second in.
    #[test]
    fn long_playback_mono_and_stereo() {
        for chans in [1usize, 2] {
            let secs = 5;
            let src: Vec<Vec<f32>> = (0..chans).map(|_| vec![0.25; 44100 * secs]).collect();
            let a = Audio::from_planar(44100, src);
            let (mut c, mut tx) = cb(a, 48000);
            let _ = tx.push(Cmd::Play { from: 0, region: 0..44100 * secs, looping: false });
            let n = run(&mut c, 480, 10_000);
            // 5 s at 48 kHz in 480-frame buffers is 500 buffers.
            assert!((499..=502).contains(&n), "{chans} ch finished after {n} buffers");
        }
    }

    #[test]
    fn long_loop_and_scan_both_ways() {
        let a = Audio::from_planar(44100, vec![vec![0.1; 44100 * 4], vec![0.1; 44100 * 4]]);
        let (mut c, mut tx) = cb(a, 48000);
        // Play a selection, scan back past its start, then forward past its end.
        let _ = tx.push(Cmd::Play { from: 44100, region: 44100..88200, looping: true });
        run(&mut c, 512, 200);
        let _ = tx.push(Cmd::Speed(-16.0));
        run(&mut c, 512, 100);
        let _ = tx.push(Cmd::Speed(16.0));
        run(&mut c, 512, 100);
        let _ = tx.push(Cmd::Speed(1.0));
        run(&mut c, 512, 1000);
        assert!(c.playing || c.shared.finished.load(Ordering::Relaxed));
    }

    /// A ramp whose sample values are their own frame index, so the output
    /// shows exactly which source frame is playing.
    fn ramp(len: usize) -> Audio {
        Audio::from_planar(48000, vec![(0..len).map(|i| i as f32).collect()])
    }

    #[test]
    fn moving_finish_marker_earlier_ends_playback_there() {
        let (mut c, mut tx) = cb(ramp(48000), 48000);
        let _ = tx.push(Cmd::Play { from: 0, region: 0..48000, looping: false });
        let mut out = vec![0.0f32; 2 * 100];
        for _ in 0..10 {
            c.render(&mut out);
        }
        let _ = tx.push(Cmd::Region(0..2000));
        let mut highest = 0.0f32;
        for _ in 0..100 {
            c.render(&mut out);
            highest = out.iter().copied().fold(highest, f32::max);
            if c.shared.finished.load(Ordering::Relaxed) {
                break;
            }
        }
        assert!(c.shared.finished.load(Ordering::Relaxed), "did not finish at the new end");
        assert!(highest < 2000.0, "played past the new finish marker: {highest}");
    }

    #[test]
    fn moving_start_marker_past_playhead_jumps_to_it() {
        let (mut c, mut tx) = cb(ramp(48000), 48000);
        let _ = tx.push(Cmd::Play { from: 0, region: 0..48000, looping: false });
        let mut out = vec![0.0f32; 2 * 100];
        for _ in 0..10 {
            c.render(&mut out);
        }
        let _ = tx.push(Cmd::Region(10_000..48000));
        c.render(&mut out);
        assert_eq!(out[0], 10_000.0);
    }

    #[test]
    fn looping_wraps_when_finish_moves_before_playhead() {
        let (mut c, mut tx) = cb(ramp(48000), 48000);
        let _ = tx.push(Cmd::Play { from: 5000, region: 0..48000, looping: true });
        let mut out = vec![0.0f32; 2 * 100];
        c.render(&mut out);
        let _ = tx.push(Cmd::Region(1000..3000));
        c.render(&mut out);
        assert_eq!(out[0], 1000.0);
        assert!(!c.shared.finished.load(Ordering::Relaxed));
    }

    #[test]
    fn widening_region_does_not_interrupt() {
        let (mut c, mut tx) = cb(ramp(48000), 48000);
        let _ = tx.push(Cmd::Play { from: 0, region: 0..2000, looping: false });
        let mut out = vec![0.0f32; 2 * 100];
        c.render(&mut out);
        let _ = tx.push(Cmd::Region(0..40_000));
        c.render(&mut out);
        // Carries straight on from frame 100.
        assert_eq!(out[0], 100.0);
    }

    #[test]
    fn plays_region_then_finishes() {
        let a = Audio::from_planar(48000, vec![vec![0.5; 1000]]);
        let (mut c, mut tx) = cb(a, 48000);
        let _ = tx.push(Cmd::Play { from: 0, region: 0..1000, looping: false });
        let mut out = vec![0.0f32; 2 * 600];
        c.render(&mut out);
        assert!((out[0] - 0.5).abs() < 1e-6 && (out[1] - 0.5).abs() < 1e-6);
        c.render(&mut out);
        assert!(c.shared.finished.load(Ordering::Relaxed));
        assert_eq!(out[2 * 599], 0.0);
    }

    #[test]
    fn loops_and_resamples() {
        let a = Audio::from_planar(24000, vec![(0..100).map(|i| i as f32).collect()]);
        let (mut c, mut tx) = cb(a, 48000);
        let _ = tx.push(Cmd::Play { from: 0, region: 0..100, looping: true });
        let mut out = vec![0.0f32; 2 * 1000];
        c.render(&mut out);
        assert!(!c.shared.finished.load(Ordering::Relaxed));
        // Half-speed read: frame 2 of output is source frame 1.
        assert!((out[4] - 1.0).abs() < 1e-4, "{}", out[4]);
    }

    #[test]
    fn reverse_scan_moves_back() {
        let a = Audio::from_planar(48000, vec![vec![0.1; 48000]]);
        let (mut c, mut tx) = cb(a, 48000);
        let _ = tx.push(Cmd::Play { from: 24000, region: 0..48000, looping: false });
        let _ = tx.push(Cmd::Speed(-4.0));
        let mut out = vec![0.0f32; 2 * 1000];
        c.render(&mut out);
        let p = c.shared.pos.load(Ordering::Relaxed);
        assert!(p < 24000 - 3900 && p > 24000 - 4100, "{p}");
    }

    #[test]
    fn rewinding_from_the_very_end_goes_back_from_it() {
        let a = Audio::from_planar(48000, vec![vec![0.1; 48000]]);
        let (mut c, mut tx) = cb(a, 48000);
        // The cursor after End is the length itself.
        let _ = tx.push(Cmd::Play { from: 48000, region: 0..48000, looping: false });
        let _ = tx.push(Cmd::Speed(-4.0));
        let mut out = vec![0.0f32; 2 * 1000];
        c.render(&mut out);
        let p = c.shared.pos.load(Ordering::Relaxed);
        assert!(p < 48000 - 3900 && p > 48000 - 4100, "{p}");
        assert!(out.iter().any(|s| *s != 0.0), "audio is heard");
    }

    #[test]
    fn playing_forward_from_the_very_end_just_finishes() {
        let a = Audio::from_planar(48000, vec![vec![0.1; 48000]]);
        let (mut c, mut tx) = cb(a, 48000);
        let _ = tx.push(Cmd::Play { from: 48000, region: 0..48000, looping: false });
        assert_eq!(run(&mut c, 256, 10), 1);
        assert_eq!(c.shared.pos.load(Ordering::Relaxed), 48000);
    }

    /// Silences everything it's given.
    struct Zero;
    impl Processor for Zero {
        fn set_params(&mut self, _: &[f32]) {}
        fn reset(&mut self) {}
        fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
            for b in bufs.iter_mut() {
                b.fill(0.0);
            }
        }
    }

    /// Left 0.25, right 0.5; play some and return the last output frame.
    fn last_frame(cmds: Vec<Cmd>) -> (f32, f32) {
        let a = Audio::from_planar(48000, vec![vec![0.25; 48000], vec![0.5; 48000]]);
        let (mut c, mut tx) = cb(a, 48000);
        for cmd in cmds {
            let _ = tx.push(cmd);
        }
        let _ = tx.push(Cmd::Play { from: 0, region: 0..48000, looping: false });
        let mut out = vec![0.0f32; 2 * 4000];
        c.render(&mut out);
        (out[2 * 3999], out[2 * 3999 + 1])
    }

    #[test]
    fn preview_processes_only_the_selected_channels() {
        let right = ChannelMask::only(1);
        let (l, r) =
            last_frame(vec![Cmd::Processor(Some(Box::new(Zero))), Cmd::Channels(right, ChannelPlayback::All)]);
        assert_eq!((l, r), (0.25, 0.0));
        // Every channel selected: the whole preview is processed.
        let (l, r) = last_frame(vec![Cmd::Processor(Some(Box::new(Zero)))]);
        assert_eq!((l, r), (0.0, 0.0));
    }

    /// Replacing (or removing) a preview processor stops it on the audio
    /// thread before it's retired to the UI thread.
    #[test]
    fn replaced_processor_is_stopped_before_retiring() {
        use std::sync::atomic::AtomicUsize;
        struct Counted(Arc<AtomicUsize>);
        impl Processor for Counted {
            fn set_params(&mut self, _: &[f32]) {}
            fn reset(&mut self) {}
            fn process(&mut self, _: u64, _: &mut [&mut [f32]]) {}
            fn stop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let stops = Arc::new(AtomicUsize::new(0));
        let a = Audio::from_planar(48000, vec![vec![0.1; 48000]]);
        let (mut c, mut tx) = cb(a, 48000);
        let _ = tx.push(Cmd::Processor(Some(Box::new(Counted(stops.clone())))));
        let _ = tx.push(Cmd::Play { from: 0, region: 0..48000, looping: false });
        let mut out = vec![0.0f32; 2 * 256];
        c.render(&mut out);
        assert_eq!(stops.load(Ordering::Relaxed), 0);
        let _ = tx.push(Cmd::Processor(None));
        c.render(&mut out);
        assert_eq!(stops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn unselected_channels_play_muted_or_solo() {
        let left = ChannelMask::only(0);
        assert_eq!(last_frame(vec![Cmd::Channels(left, ChannelPlayback::All)]), (0.25, 0.5));
        assert_eq!(last_frame(vec![Cmd::Channels(left, ChannelPlayback::MuteUnselected)]), (0.25, 0.0));
        assert_eq!(last_frame(vec![Cmd::Channels(left, ChannelPlayback::Solo)]), (0.25, 0.25));
        // All selected: nothing changes in any mode.
        assert_eq!(last_frame(vec![Cmd::Channels(ChannelMask::ALL, ChannelPlayback::Solo)]), (0.25, 0.5));
    }
}
