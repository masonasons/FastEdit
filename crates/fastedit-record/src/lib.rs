//! Recording: from input devices, from everything the system plays, and
//! from individual applications, any mix of them at once.
//!
//! Each chosen source is captured on its own thread by the platform backend
//! (`win.rs`: WASAPI device capture, process loopback and endpoint
//! loopback, after FastRoute's `capture.cpp`; `mac.rs`: Core Audio devices
//! and process taps; `linux.rs`: the PulseAudio API, which PipeWire serves),
//! which writes interleaved `f32` frames, already at the recording's rate
//! and channel count, into that source's ring ([`Sink`]). A mixer thread,
//! paced by the wall clock, reads every ring (correcting each one's clock
//! drift, `mixer.rs`), adds them up and queues the result for the UI to
//! [`Recorder::read`]. A source that's silent or stalls doesn't hold the
//! others up: its ring just runs dry and it contributes silence until its
//! audio comes back.
//!
//! Sources are named by [`SourceId`]s that stay the same between runs (an
//! app by its program, not its process id), so a setup can be saved.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

mod mixer;

#[cfg(target_os = "linux")]
mod linux;
// The Linux backend's plain logic, tested on every OS.
#[cfg(any(test, target_os = "linux"))]
mod linux_logic;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use mac as os;
#[cfg(windows)]
use win as os;

/// A source, as saved: `device:<platform id>`, `system`, or `app:<program>`
/// (Windows: the executable's file name, "firefox.exe"; macOS: the bundle
/// id, "org.mozilla.firefox"; Linux: the application's binary or name).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(pub String);

impl SourceId {
    pub const SYSTEM: &'static str = "system";

    pub fn system() -> Self {
        SourceId(Self::SYSTEM.to_string())
    }
    pub fn device(platform_id: &str) -> Self {
        SourceId(format!("device:{platform_id}"))
    }
    pub fn app(program: &str) -> Self {
        SourceId(format!("app:{program}"))
    }
    pub fn kind(&self) -> Option<SourceKind> {
        if self.0 == Self::SYSTEM {
            Some(SourceKind::System)
        } else if self.0.starts_with("device:") {
            Some(SourceKind::Device)
        } else if self.0.starts_with("app:") {
            Some(SourceKind::App)
        } else {
            None
        }
    }
    /// What follows `device:` / `app:`.
    pub fn key(&self) -> &str {
        self.0.split_once(':').map_or("", |(_, k)| k)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    /// A microphone, line in, or other input.
    Device,
    /// Everything the system plays (except FastEdit itself, where the
    /// system allows leaving it out).
    System,
    /// One application (and its helper processes).
    App,
}

/// A source that can be recorded now.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceInfo {
    pub id: SourceId,
    /// As shown and spoken: "Microphone Array (Realtek Audio)", "Firefox".
    pub name: String,
    pub kind: SourceKind,
    /// The system's default input (devices only).
    pub default: bool,
}

/// What this system can record, with the reason when it can't.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Support {
    pub devices: Result<(), String>,
    pub system: Result<(), String>,
    pub apps: Result<(), String>,
}

/// Why something failed, as a sentence to show or speak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    NotSupported(String),
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotSupported(s) | Error::Failed(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

pub(crate) fn failed(s: impl Into<String>) -> Error {
    Error::Failed(s.into())
}

/// What can be recorded on this system.
pub fn support() -> Support {
    os::support()
}

/// Every source that can be recorded right now: input devices (the default
/// first), system audio, then the applications that have audio open,
/// sorted by name. Applications that aren't playing at the moment may be
/// missing; a saved app source still records once it's running.
pub fn sources() -> Result<Vec<SourceInfo>, Error> {
    let mut v = os::sources()?;
    v.sort_by(|a, b| {
        let rank = |s: &SourceInfo| match s.kind {
            SourceKind::Device => (0, !s.default),
            SourceKind::System => (1, false),
            SourceKind::App => (2, false),
        };
        rank(a).cmp(&rank(b)).then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    v.dedup_by(|a, b| a.id == b.id);
    Ok(v)
}

/// A friendly name for a source id that isn't available now (a saved app
/// that isn't running): the program's name without its extension.
pub fn fallback_name(id: &SourceId) -> String {
    match id.kind() {
        Some(SourceKind::System) => "System audio".to_string(),
        Some(SourceKind::App) => {
            let k = id.key();
            let k = k.rsplit(['/', '\\']).next().unwrap_or(k);
            let k = k.strip_suffix(".exe").or_else(|| k.strip_suffix(".EXE")).unwrap_or(k);
            // A bundle id: its last part.
            let k = if k.contains('.') && !k.contains(' ') { k.rsplit('.').next().unwrap_or(k) } else { k };
            let mut c = k.chars();
            c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
        }
        _ => id.key().to_string(),
    }
}

// --------------------------------------------------------------------- sinks

/// How a source is doing, shared between its capture and the recorder.
pub(crate) struct SourceState {
    pub name: String,
    /// Set (once) when the source fails or ends: why, to tell the user.
    pub problem: Mutex<Option<String>>,
    pub ended: AtomicBool,
    /// Frames the ring had no room for.
    pub dropped: AtomicU64,
}

/// Where a backend's capture writes: interleaved `f32` frames at the
/// recording's rate and channel count. `write` never blocks or allocates;
/// call it from the capture thread (or the system's audio callback).
pub struct Sink {
    tx: rtrb::Producer<f32>,
    channels: usize,
    state: Arc<SourceState>,
}

impl Sink {
    /// The recording's channel count.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Queue interleaved frames (`data.len()` a multiple of `channels()`).
    /// What doesn't fit is dropped (and counted).
    pub fn write(&mut self, data: &[f32]) {
        let ch = self.channels;
        let room = self.tx.slots() / ch * ch;
        let n = (data.len() / ch * ch).min(room);
        if n < data.len() {
            self.state.dropped.fetch_add(((data.len() - n) / ch) as u64, Ordering::Relaxed);
        }
        if let Ok(mut chunk) = self.tx.write_chunk_uninit(n) {
            let (a, b) = chunk.as_mut_slices();
            for (d, s) in a.iter_mut().chain(b.iter_mut()).zip(&data[..n]) {
                d.write(*s);
            }
            // SAFETY: every slot was written above.
            unsafe { chunk.commit_all() };
        }
    }

    /// Queue `frames` frames of silence (a source that reports a silent
    /// packet).
    pub fn write_silence(&mut self, frames: usize) {
        let zeros = [0f32; 256];
        let mut left = frames * self.channels;
        while left > 0 {
            let n = left.min(zeros.len() / self.channels * self.channels).max(self.channels);
            self.write(&zeros[..n]);
            left = left.saturating_sub(n);
        }
    }

    /// Queue frames of `src_channels` interleaved channels, mapped to the
    /// recording's channels: mono goes to every channel; more channels than
    /// wanted are mixed down (a stereo pair to mono averages; beyond the
    /// pair, extra channels are dropped).
    pub fn write_mapped(&mut self, data: &[f32], src_channels: usize) {
        if src_channels == self.channels || src_channels == 0 {
            self.write(data);
            return;
        }
        let ch = self.channels;
        let mut buf = [0f32; 512];
        let per = buf.len() / ch;
        let frames = data.len() / src_channels;
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(per);
            for f in 0..n {
                let src = &data[(done + f) * src_channels..(done + f + 1) * src_channels];
                let out = &mut buf[f * ch..(f + 1) * ch];
                map_frame(src, out);
            }
            self.write(&buf[..n * ch]);
            done += n;
        }
    }

    /// The source has failed or ended; say why. Later calls are ignored.
    pub fn fail(&self, why: impl Into<String>) {
        if let Ok(mut p) = self.state.problem.lock()
            && p.is_none()
        {
            *p = Some(why.into());
        }
        self.state.ended.store(true, Ordering::Release);
    }

    /// The source's name, for messages.
    pub fn name(&self) -> &str {
        &self.state.name
    }
}

/// Makes [`Sink`]s for one source: one per stream the source turns out to
/// have (a Linux application can have several, and start more while
/// recording). Each sink is a separate input to the mixer, so streams of
/// the same source are mixed, not run together. Cheap to clone; `Send`, so
/// a backend may keep it on its own thread and call [`sink`](Self::sink)
/// whenever a new stream appears.
#[derive(Clone)]
pub struct SinkMaker {
    rate: u32,
    channels: usize,
    state: Arc<SourceState>,
    new_inputs: std::sync::mpsc::Sender<mixer::Input>,
}

impl SinkMaker {
    /// A new sink, already connected to the mixer.
    pub fn sink(&self) -> Sink {
        let (tx, rx) = rtrb::RingBuffer::new(self.rate as usize * self.channels * RING_SECS);
        let _ = self.new_inputs.send(mixer::Input::new(rx, self.channels, self.rate));
        Sink { tx, channels: self.channels, state: self.state.clone() }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The source's name, for messages.
    pub fn name(&self) -> &str {
        &self.state.name
    }

    /// The source has failed or ended; say why (see [`Sink::fail`]).
    pub fn fail(&self, why: impl Into<String>) {
        if let Ok(mut p) = self.state.problem.lock()
            && p.is_none()
        {
            *p = Some(why.into());
        }
        self.state.ended.store(true, Ordering::Release);
    }
}

/// One frame from `src.len()` channels into `out.len()` channels.
fn map_frame(src: &[f32], out: &mut [f32]) {
    match (src.len(), out.len()) {
        (_, 0) | (0, _) => out.fill(0.0),
        (1, _) => out.fill(src[0]),
        (_, 1) => out[0] = (src[0] + src[1]) * 0.5,
        // Several to several: channel for channel, then the pair again.
        (s, _) => {
            for (i, d) in out.iter_mut().enumerate() {
                *d = if i < s { src[i] } else { src[i % 2] };
            }
        }
    }
}

/// A running capture. Dropping it stops the capture (and joins its thread).
pub(crate) trait Capture: Send {}

// ------------------------------------------------------------------ recorder

/// Seconds of audio each source's ring holds.
const RING_SECS: usize = 4;
/// Seconds of mixed audio waiting for the UI.
const OUT_SECS: usize = 60;

/// A recording in progress. The UI calls [`read`](Self::read) regularly
/// (every 40 ms or so) to take the mixed audio.
pub struct Recorder {
    rate: u32,
    channels: usize,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    peak: Arc<AtomicU32>,
    mixer: Option<JoinHandle<()>>,
    out: rtrb::Consumer<f32>,
    states: Vec<Arc<SourceState>>,
    reported: Vec<bool>,
    captures: Vec<Box<dyn Capture>>,
}

impl Recorder {
    /// Start recording `sources` at `rate` Hz, `channels` channels (1 or 2).
    /// Sources that can't start are left out and listed (as sentences) in
    /// the second value; it's an error only if none start.
    pub fn start(sources: &[SourceId], rate: u32, channels: usize) -> Result<(Recorder, Vec<String>), Error> {
        if sources.is_empty() {
            return Err(failed("Choose something to record from first (Recording Setup, Shift+F9)."));
        }
        let channels = channels.clamp(1, 2);
        let rate = rate.clamp(8000, 384_000);
        let available = os::sources().unwrap_or_default();
        // The mixer first: sources connect to it as their streams open.
        let (out_tx, out) = rtrb::RingBuffer::new(rate as usize * channels * OUT_SECS);
        let (new_inputs, inputs_rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU32::new(0));
        let mixer = {
            let (stop, paused, peak) = (stop.clone(), paused.clone(), peak.clone());
            std::thread::Builder::new()
                .name("fastedit-record-mixer".into())
                .spawn(move || mixer::run(inputs_rx, out_tx, rate, channels, stop, paused, peak))
                .map_err(|e| failed(format!("The recording could not start: {e}.")))?
        };
        let mut states = Vec::new();
        let mut captures: Vec<Box<dyn Capture>> = Vec::new();
        let mut problems = Vec::new();
        for id in sources {
            let name = available.iter().find(|s| &s.id == id).map_or_else(|| fallback_name(id), |s| s.name.clone());
            let state = Arc::new(SourceState {
                name: name.clone(),
                problem: Mutex::new(None),
                ended: AtomicBool::new(false),
                dropped: AtomicU64::new(0),
            });
            let maker = SinkMaker { rate, channels, state: state.clone(), new_inputs: new_inputs.clone() };
            match os::open(id, &name, maker) {
                Ok(c) => {
                    captures.push(c);
                    states.push(state);
                }
                Err(e) => problems.push(format!("{name}: {e}")),
            }
        }
        let reported = vec![false; states.len()];
        let mut rec = Recorder { rate, channels, stop, paused, peak, mixer: Some(mixer), out, states, reported, captures };
        if rec.captures.is_empty() {
            rec.stop();
            return Err(failed(problems.join(" ")));
        }
        Ok((rec, problems))
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Append the mixed audio recorded since the last call to `out` (one
    /// `Vec` per channel); returns the number of frames added.
    pub fn read(&mut self, out: &mut [Vec<f32>]) -> usize {
        let ch = self.channels;
        let n = self.out.slots() / ch * ch;
        let Ok(chunk) = self.out.read_chunk(n) else { return 0 };
        let (a, b) = chunk.as_slices();
        for (i, s) in a.iter().chain(b.iter()).enumerate() {
            if let Some(v) = out.get_mut(i % ch) {
                v.push(*s);
            }
        }
        chunk.commit_all();
        n / ch
    }

    /// The loudest sample (0–1+) since the last call.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }

    /// Pause (nothing is kept while paused) or resume.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Sources that failed or ended since the last call, as sentences.
    pub fn problems(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for (i, s) in self.states.iter().enumerate() {
            if !self.reported[i] && s.ended.load(Ordering::Acquire) {
                self.reported[i] = true;
                let why = s.problem.lock().ok().and_then(|p| p.clone()).unwrap_or_else(|| "it stopped".into());
                out.push(format!("{}: {why}", s.name));
            }
        }
        out
    }

    /// Stop capturing. Call [`read`](Self::read) afterwards for the last of
    /// the audio.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(m) = self.mixer.take() {
            let _ = m.join();
        }
        self.captures.clear();
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod os {
    use super::*;
    pub fn support() -> Support {
        let no = || Err("Recording isn't available on this system.".to_string());
        Support { devices: no(), system: no(), apps: no() }
    }
    pub fn sources() -> Result<Vec<SourceInfo>, Error> {
        Ok(Vec::new())
    }
    pub fn open(_: &SourceId, _: &str, _: SinkMaker) -> Result<Box<dyn Capture>, Error> {
        Err(Error::NotSupported("Recording isn't available on this system.".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        assert_eq!(SourceId::system().kind(), Some(SourceKind::System));
        let d = SourceId::device("{0.0.1.00000000}.{abc}");
        assert_eq!(d.kind(), Some(SourceKind::Device));
        assert_eq!(d.key(), "{0.0.1.00000000}.{abc}");
        assert_eq!(SourceId::app("firefox.exe").key(), "firefox.exe");
        assert_eq!(SourceId("nonsense".into()).kind(), None);
    }

    #[test]
    fn names_for_missing_apps() {
        assert_eq!(fallback_name(&SourceId::app("firefox.exe")), "Firefox");
        assert_eq!(fallback_name(&SourceId::app("com.hnc.Discord")), "Discord");
        assert_eq!(fallback_name(&SourceId::app("spotify")), "Spotify");
        assert_eq!(fallback_name(&SourceId::system()), "System audio");
    }

    #[test]
    fn channel_mapping() {
        let mut o = [0.0; 2];
        map_frame(&[0.5], &mut o);
        assert_eq!(o, [0.5, 0.5]);
        let mut m = [0.0; 1];
        map_frame(&[1.0, 0.0], &mut m);
        assert_eq!(m, [0.5]);
        let mut o = [0.0; 2];
        map_frame(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6], &mut o);
        assert_eq!(o, [0.1, 0.2]);
    }

    #[test]
    fn sinks_write_whole_frames_and_count_what_doesnt_fit() {
        let (tx, rx) = rtrb::RingBuffer::new(8);
        let state = Arc::new(SourceState {
            name: "x".into(),
            problem: Mutex::new(None),
            ended: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
        });
        let mut s = Sink { tx, channels: 2, state: state.clone() };
        s.write(&[1.0; 6]);
        s.write(&[2.0; 6]); // room for 1 more frame only
        assert_eq!(rx.slots(), 8);
        assert_eq!(state.dropped.load(Ordering::Relaxed), 2);
        s.write_mapped(&[0.25], 1);
        s.fail("gone");
        s.fail("ignored");
        assert_eq!(state.problem.lock().unwrap().as_deref(), Some("gone"));
        assert!(state.ended.load(Ordering::Relaxed));
    }
}
