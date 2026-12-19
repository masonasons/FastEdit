//! Loading (anything Symphonia decodes) and saving (WAV, FLAC, MP3, Ogg
//! Vorbis; the compressed encoders live in `encode.rs`).

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::audio::{Audio, AudioBuilder};
use crate::progress::{Cancelled, Progress};

#[derive(Debug)]
pub enum IoError {
    Io(std::io::Error),
    Unsupported(String),
    Decode(String),
    Encode(String),
    /// Stopped through the operation's [`Progress`]: not a failure.
    Cancelled,
}

impl IoError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, IoError::Cancelled)
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IoError::Io(e) => write!(f, "{e}"),
            IoError::Unsupported(s) => write!(f, "Unsupported file: {s}"),
            IoError::Decode(s) => write!(f, "Could not decode audio: {s}"),
            IoError::Encode(s) => write!(f, "Could not write audio: {s}"),
            IoError::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl std::error::Error for IoError {}

impl From<std::io::Error> for IoError {
    fn from(e: std::io::Error) -> Self {
        IoError::Io(e)
    }
}

impl From<Cancelled> for IoError {
    fn from(_: Cancelled) -> Self {
        IoError::Cancelled
    }
}

/// File-open filter string for native dialogs (wxWidgets wildcard syntax).
pub const OPEN_WILDCARD: &str = "Audio files|*.wav;*.wave;*.flac;*.mp3;*.ogg;*.oga;*.opus;*.m4a;*.mp4;*.aac;*.aif;*.aiff;*.caf;*.mka;*.webm|All files|*.*";

/// A file that keeps count of how far into it the decoder has read, for
/// progress when the stream doesn't say how many frames it holds.
struct CountingSource {
    file: File,
    pos: Arc<AtomicU64>,
}

impl Read for CountingSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.pos.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl Seek for CountingSource {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = self.file.seek(to)?;
        self.pos.store(p, Ordering::Relaxed);
        Ok(p)
    }
}

impl MediaSource for CountingSource {
    fn is_seekable(&self) -> bool {
        self.file.is_seekable()
    }
    fn byte_len(&self) -> Option<u64> {
        self.file.byte_len()
    }
}

/// Decode an audio file into memory.
pub fn load(path: &Path) -> Result<Audio, IoError> {
    load_with(path, &Progress::none())
}

/// [`load`], reporting progress (stage "Decoding") and stopping with
/// [`IoError::Cancelled`] if cancelled. The total is the stream's frame
/// count when the container gives one, otherwise the file's size in bytes
/// (and the work done is how far the decoder has read).
pub fn load_with(path: &Path, progress: &Progress) -> Result<Audio, IoError> {
    progress.set_stage("Decoding");
    progress.set_total(0);
    progress.set_done(0);
    progress.check()?;
    let file = File::open(path)?;
    let bytes = file.metadata().map_or(0, |m| m.len());
    let read_pos = Arc::new(AtomicU64::new(0));
    let source = CountingSource { file, pos: read_pos.clone() };
    let mss = MediaSourceStream::new(Box::new(source), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        // Gapless: trim MP3/AAC encoder delay and padding, so a file saved
        // and reopened doesn't grow silence at the start each round trip.
        .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .map_err(|e| IoError::Unsupported(e.to_string()))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| IoError::Unsupported("no audio track".into()))?;
    let track_id = track.id;
    let is_opus = track.codec_params.codec == symphonia::core::codecs::CODEC_TYPE_OPUS;
    let mut rate = track.codec_params.sample_rate;
    let mut channels = track.codec_params.channels.map(|c| c.count());
    let mut decoder = codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| IoError::Unsupported(e.to_string()))?;
    // Count frames if the stream says how many; otherwise bytes read.
    let frames_total = track.codec_params.n_frames.filter(|&n| n > 0);
    progress.set_total(frames_total.unwrap_or(bytes));
    let mut decoded_frames = 0u64;

    let mut builder: Option<AudioBuilder> = None;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    loop {
        progress.check()?;
        match frames_total {
            Some(total) => progress.set_done(decoded_frames.min(total)),
            None => progress.set_done(read_pos.load(Ordering::Relaxed).min(bytes)),
        }
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => return Err(IoError::Decode(e.to_string())),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) => continue, // skip corrupt frame
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(IoError::Decode(e.to_string())),
        };
        let spec = *decoded.spec();
        decoded_frames += decoded.frames() as u64;
        rate.get_or_insert(spec.rate);
        let ch = *channels.get_or_insert(spec.channels.count());
        let sb = match &mut sample_buf {
            Some(sb) if sb.capacity() >= decoded.capacity() * ch => sb,
            _ => sample_buf.insert(SampleBuffer::new(decoded.capacity() as u64, spec)),
        };
        sb.copy_interleaved_ref(decoded);
        let b = builder.get_or_insert_with(|| AudioBuilder::new(rate.unwrap_or(44100), ch));
        b.push_interleaved(sb.samples());
    }
    let rate = rate.ok_or_else(|| IoError::Decode("unknown sample rate".into()))?;
    let mut audio = match builder {
        Some(b) => b.finish(),
        None => Audio::empty(rate, channels.unwrap_or(2).max(1)),
    };
    // Ogg Opus marks its end padding with the last page's granule position.
    if is_opus
        && let Some(len) = crate::opus::ogg_opus_length(path)
        && (len as usize) < audio.len()
    {
        audio.crop(0..len as usize);
    }
    progress.finish();
    Ok(audio)
}

/// Symphonia's decoders plus Opus (libopus, `opus.rs`): Symphonia reads Ogg
/// and Matroska Opus streams but has no decoder for them.
fn codecs() -> &'static symphonia::core::codecs::CodecRegistry {
    static REG: std::sync::OnceLock<symphonia::core::codecs::CodecRegistry> = std::sync::OnceLock::new();
    REG.get_or_init(|| {
        let mut r = symphonia::core::codecs::CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut r);
        r.register_all::<crate::opus::OpusDecoder>();
        r
    })
}

/// Output sample format for WAV.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WavFormat {
    Pcm16,
    #[default]
    Pcm24,
    Float32,
}

impl WavFormat {
    pub const ALL: [WavFormat; 3] = [WavFormat::Pcm16, WavFormat::Pcm24, WavFormat::Float32];
    pub fn label(self) -> &'static str {
        match self {
            WavFormat::Pcm16 => "WAV, 16-bit PCM (dithered)",
            WavFormat::Pcm24 => "WAV, 24-bit PCM",
            WavFormat::Float32 => "WAV, 32-bit float",
        }
    }
}

/// Output file format and its settings (the Save As choices).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveFormat {
    Wav(WavFormat),
    /// 16-bit (TPDF dithered) or 24-bit.
    Flac { bits: u8 },
    /// Constant bitrate.
    Mp3 { kbps: u16 },
    /// VBR quality 0..=10, like `oggenc -q`.
    Vorbis { quality: u8 },
    /// Ogg Opus at this bitrate (per stereo pair above two channels).
    Opus { kbps: u16 },
}

impl Default for SaveFormat {
    fn default() -> Self {
        SaveFormat::Wav(WavFormat::Pcm24)
    }
}

impl SaveFormat {
    /// The choices offered in the Save As dialog, in order.
    pub const ALL: &'static [SaveFormat] = &[
        SaveFormat::Wav(WavFormat::Pcm16),
        SaveFormat::Wav(WavFormat::Pcm24),
        SaveFormat::Wav(WavFormat::Float32),
        SaveFormat::Flac { bits: 16 },
        SaveFormat::Flac { bits: 24 },
        SaveFormat::Mp3 { kbps: 128 },
        SaveFormat::Mp3 { kbps: 192 },
        SaveFormat::Mp3 { kbps: 256 },
        SaveFormat::Mp3 { kbps: 320 },
        SaveFormat::Vorbis { quality: 3 },
        SaveFormat::Vorbis { quality: 5 },
        SaveFormat::Vorbis { quality: 7 },
        SaveFormat::Vorbis { quality: 9 },
        SaveFormat::Opus { kbps: 64 },
        SaveFormat::Opus { kbps: 96 },
        SaveFormat::Opus { kbps: 128 },
        SaveFormat::Opus { kbps: 192 },
    ];

    pub fn label(self) -> String {
        match self {
            SaveFormat::Wav(w) => w.label().to_string(),
            SaveFormat::Flac { bits } => format!("FLAC, {bits}-bit"),
            SaveFormat::Mp3 { kbps } => format!("MP3, {kbps} kbps"),
            SaveFormat::Vorbis { quality } => format!("Ogg Vorbis, quality {quality}"),
            SaveFormat::Opus { kbps } => format!("Ogg Opus, {kbps} kbps"),
        }
    }

    /// Stable key for settings files.
    pub fn key(self) -> String {
        match self {
            SaveFormat::Wav(WavFormat::Pcm16) => "pcm16".into(),
            SaveFormat::Wav(WavFormat::Pcm24) => "pcm24".into(),
            SaveFormat::Wav(WavFormat::Float32) => "float32".into(),
            SaveFormat::Flac { bits } => format!("flac{bits}"),
            SaveFormat::Mp3 { kbps } => format!("mp3-{kbps}"),
            SaveFormat::Vorbis { quality } => format!("vorbis-{quality}"),
            SaveFormat::Opus { kbps } => format!("opus-{kbps}"),
        }
    }

    /// Parse a [`key`](Self::key) (including the WAV keys saved before other
    /// formats existed). Unknown or out-of-range settings give `None`.
    pub fn from_key(key: &str) -> Option<SaveFormat> {
        let key = key.trim();
        match key {
            "pcm16" => return Some(SaveFormat::Wav(WavFormat::Pcm16)),
            "pcm24" => return Some(SaveFormat::Wav(WavFormat::Pcm24)),
            "float32" => return Some(SaveFormat::Wav(WavFormat::Float32)),
            _ => {}
        }
        if let Some(b) = key.strip_prefix("flac") {
            let bits = b.parse().ok()?;
            return matches!(bits, 16 | 24).then_some(SaveFormat::Flac { bits });
        }
        if let Some(k) = key.strip_prefix("mp3-") {
            let kbps = k.parse().ok()?;
            return crate::encode::MP3_KBPS.contains(&kbps).then_some(SaveFormat::Mp3 { kbps });
        }
        if let Some(q) = key.strip_prefix("vorbis-") {
            let quality = q.parse().ok()?;
            return (quality <= 10).then_some(SaveFormat::Vorbis { quality });
        }
        if let Some(k) = key.strip_prefix("opus-") {
            let kbps = k.parse().ok()?;
            return crate::opus::OPUS_KBPS.contains(&kbps).then_some(SaveFormat::Opus { kbps });
        }
        None
    }

    /// File extension (without the dot).
    pub fn extension(self) -> &'static str {
        match self {
            SaveFormat::Wav(_) => "wav",
            SaveFormat::Flac { .. } => "flac",
            SaveFormat::Mp3 { .. } => "mp3",
            SaveFormat::Vorbis { .. } => "ogg",
            SaveFormat::Opus { .. } => "opus",
        }
    }

    /// Whether a file with extension `ext` (no dot, any case) is in this
    /// format's family, i.e. whether Save can overwrite it in place.
    pub fn same_family(self, ext: &str) -> bool {
        let ext = ext.trim_start_matches('.').to_ascii_lowercase();
        let family: &[&str] = match self {
            SaveFormat::Wav(_) => &["wav", "wave"],
            SaveFormat::Flac { .. } => &["flac"],
            SaveFormat::Mp3 { .. } => &["mp3"],
            SaveFormat::Vorbis { .. } => &["ogg", "oga"],
            SaveFormat::Opus { .. } => &["opus"],
        };
        family.contains(&ext.as_str())
    }
}

/// Save `audio` to `path` in `format`. Writes a temp file beside `path` and
/// renames it over the target, so a failed save never clobbers the original
/// and leaves nothing behind.
pub fn save(path: &Path, audio: &Audio, format: SaveFormat) -> Result<(), IoError> {
    save_with(path, audio, format, &Progress::none())
}

/// [`save`], reporting progress in frames written (stage "Writing" for WAV,
/// "Encoding" for the rest) and stopping with [`IoError::Cancelled`] if
/// cancelled. A cancelled (or failed) save removes its temp file and never
/// touches `path`; once this returns `Ok` the file is saved.
pub fn save_with(path: &Path, audio: &Audio, format: SaveFormat, progress: &Progress) -> Result<(), IoError> {
    save_with_loop(path, audio, format, None, progress)
}

/// [`save_with`], storing `lp` as the file's loop points (WAV `smpl`
/// chunk, FLAC LOOPSTART / LOOPLENGTH comments; MP3 and Ogg Vorbis files
/// don't get them).
pub fn save_with_loop(
    path: &Path,
    audio: &Audio,
    format: SaveFormat,
    lp: Option<crate::loops::LoopPoints>,
    progress: &Progress,
) -> Result<(), IoError> {
    progress.set_stage(if matches!(format, SaveFormat::Wav(_)) { "Writing" } else { "Encoding" });
    progress.set_done(0);
    progress.set_total(audio.len() as u64);
    // Cancelled before starting: don't even create the temp file.
    progress.check()?;
    let p = progress;
    let lp = lp.filter(|l| l.end <= audio.len() as u64);
    match format {
        SaveFormat::Wav(w) => via_temp(path, p, |tmp| {
            write_wav(tmp, audio, w, p)?;
            match lp {
                Some(l) => crate::loops::add_to_wav(tmp, l, audio.rate()).map_err(IoError::from),
                None => Ok(()),
            }
        }),
        SaveFormat::Flac { bits } => via_temp(path, p, |tmp| {
            crate::encode::write_flac(tmp, audio, bits, p)?;
            match lp {
                Some(l) => crate::loops::add_to_flac(tmp, l).map_err(IoError::from),
                None => Ok(()),
            }
        }),
        SaveFormat::Mp3 { kbps } => via_temp(path, p, |tmp| crate::encode::write_mp3(tmp, audio, kbps, p)),
        SaveFormat::Vorbis { quality } => {
            via_temp(path, p, |tmp| crate::encode::write_vorbis(tmp, audio, quality, p))
        }
        SaveFormat::Opus { kbps } => via_temp(path, p, |tmp| crate::opus::write_opus(tmp, audio, kbps, p)),
    }?;
    progress.finish();
    Ok(())
}

/// Run `write` against a temp path, then rename it to `path`. On any error,
/// cancelling included, the temp file is removed and `path` is untouched.
/// `write` must close the file before returning (its writers are locals, so
/// they're dropped, and the file closed, by the time it returns).
fn via_temp(
    path: &Path,
    progress: &Progress,
    write: impl FnOnce(&Path) -> Result<(), IoError>,
) -> Result<(), IoError> {
    let tmp = path.with_extension("fastedit-tmp");
    let result = write(&tmp)
        // A cancel that came in during the last block still counts.
        .and_then(|()| progress.check().map_err(IoError::from))
        .and_then(|()| std::fs::rename(&tmp, path).map_err(IoError::from));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Triangular (TPDF) dither noise, ±1 LSB peak, for reducing to 16 bits.
pub(crate) struct Tpdf(u64);

impl Tpdf {
    pub(crate) fn new() -> Self {
        Tpdf(0x2545_F491_4F6C_DD1D)
    }

    fn uniform(&mut self) -> f32 {
        // xorshift
        let r = &mut self.0;
        *r ^= *r << 13;
        *r ^= *r >> 7;
        *r ^= *r << 17;
        (*r >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Two uniform variates -> triangular noise in LSBs.
    pub(crate) fn next(&mut self) -> f32 {
        self.uniform() - self.uniform()
    }
}

/// Write `audio` as a WAV file. 16-bit output gets TPDF dither.
pub fn save_wav(path: &Path, audio: &Audio, format: WavFormat) -> Result<(), IoError> {
    save_with(path, audio, SaveFormat::Wav(format), &Progress::none())
}

/// WAV frames written between progress reports.
const WAV_BLOCK: usize = 8192;

/// Write a WAV file to `path` (the temp file), reporting frames written.
fn write_wav(path: &Path, audio: &Audio, format: WavFormat, progress: &Progress) -> Result<(), IoError> {
    let (bits, sample_format) = match format {
        WavFormat::Pcm16 => (16, hound::SampleFormat::Int),
        WavFormat::Pcm24 => (24, hound::SampleFormat::Int),
        WavFormat::Float32 => (32, hound::SampleFormat::Float),
    };
    let spec = hound::WavSpec {
        channels: audio.channels() as u16,
        sample_rate: audio.rate(),
        bits_per_sample: bits,
        sample_format,
    };
    let enc = |e: hound::Error| IoError::Encode(e.to_string());
    let mut w = hound::WavWriter::create(path, spec).map_err(enc)?;
    let mut dither = Tpdf::new();
    let mut reader = crate::encode::BlockReader::new(audio, WAV_BLOCK);
    while let Some(chans) = reader.next_block() {
        let n = chans[0].len();
        for i in 0..n {
            for c in &chans {
                let s = c[i];
                match format {
                    WavFormat::Float32 => w.write_sample(s),
                    WavFormat::Pcm24 => w.write_sample((s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32),
                    WavFormat::Pcm16 => {
                        let d = dither.next();
                        w.write_sample((s * 32767.0 + d).round().clamp(-32768.0, 32767.0) as i16)
                    }
                }
                .map_err(enc)?;
            }
        }
        progress.advance(n as u64)?;
    }
    w.finalize().map_err(enc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::testing::{assert_complete, wait_for, watched};
    use std::time::{Duration, Instant};

    #[test]
    fn wav_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fastedit-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src: Vec<f32> = (0..1000).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect();
        let a = Audio::from_planar(22050, vec![src.clone(), src.iter().map(|s| -s).collect()]);
        for fmt in WavFormat::ALL {
            let p = dir.join(format!("t{fmt:?}.wav"));
            save_wav(&p, &a, fmt).unwrap();
            let b = load(&p).unwrap();
            assert_eq!(b.rate(), 22050);
            assert_eq!(b.channels(), 2);
            assert_eq!(b.len(), 1000);
            let tol = if fmt == WavFormat::Pcm16 { 1e-3 } else { 1e-5 };
            assert!((b.sample(0, 100) - src[100]).abs() < tol, "{fmt:?}");
            assert!((b.sample(1, 100) + src[100]).abs() < tol, "{fmt:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fastedit-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn channel(a: &Audio, ch: usize) -> Vec<f32> {
        let mut v = Vec::with_capacity(a.len());
        a.for_each_chunk(0..a.len(), |_, c| v.extend_from_slice(c[ch]));
        v
    }

    /// 1.5 s at 44.1 kHz: 440 Hz at -6 dB left, 660 Hz at -6 dB right.
    fn two_tone() -> Audio {
        let rate = 44100;
        let n = rate * 3 / 2;
        let tone = |f: f32| -> Vec<f32> {
            (0..n).map(|i| 0.5 * (std::f32::consts::TAU * f * i as f32 / rate as f32).sin()).collect()
        };
        Audio::from_planar(rate as u32, vec![tone(440.0), tone(660.0)])
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt() as f32
    }

    /// Normalised correlation of `dec[lag..]` against `orig` over `win`.
    fn corr(dec: &[f32], orig: &[f32], lag: usize, win: std::ops::Range<usize>) -> f32 {
        let (mut xy, mut xx, mut yy) = (0.0f64, 0.0f64, 0.0f64);
        for i in win {
            let (x, y) = (dec[i + lag] as f64, orig[i] as f64);
            xy += x * y;
            xx += x * x;
            yy += y * y;
        }
        (xy / (xx * yy).sqrt().max(1e-12)) as f32
    }

    /// Encode the two-tone signal, decode it, and check it survived: format,
    /// length (allowing encoder delay/padding), level, channel order, and
    /// that the tail wasn't dropped.
    fn lossy_roundtrip(fmt: SaveFormat) {
        let dir = test_dir(&fmt.key());
        let a = two_tone();
        let p = dir.join(format!("t.{}", fmt.extension()));
        save(&p, &a, fmt).unwrap();
        assert!(!p.with_extension("fastedit-tmp").exists());
        let b = load(&p).unwrap();
        assert_eq!(b.rate(), 44100, "{fmt:?}");
        assert_eq!(b.channels(), 2, "{fmt:?}");
        let n = a.len();
        assert!(b.len() + 16 >= n && b.len() <= n + 4096, "{fmt:?}: length {} vs {n}", b.len());

        let (ol, or) = (channel(&a, 0), channel(&a, 1));
        let (dl, dr) = (channel(&b, 0), channel(&b, 1));
        // Find the encoder delay: the lag that best lines up both channels
        // (the tones repeat every ~200 samples, so take the first good one).
        let win = 11025..n - 4096;
        let max_lag = (b.len() + 16).saturating_sub(n).min(4096);
        let scores: Vec<f32> = (0..=max_lag)
            .map(|lag| corr(&dl, &ol, lag, win.clone()) + corr(&dr, &or, lag, win.clone()))
            .collect();
        let best = scores.iter().cloned().fold(f32::MIN, f32::max);
        let lag = scores.iter().position(|&s| s >= best - 0.01).unwrap();
        let (ll, rr) = (corr(&dl, &ol, lag, win.clone()), corr(&dr, &or, lag, win.clone()));
        assert!(ll > 0.98, "{fmt:?}: left correlation {ll}");
        assert!(rr > 0.98, "{fmt:?}: right correlation {rr}");
        // Not swapped: left doesn't look like the right tone and vice versa.
        assert!(corr(&dl, &or, lag, win.clone()).abs() < 0.2, "{fmt:?}: left/right swapped?");
        assert!(corr(&dr, &ol, lag, win.clone()).abs() < 0.2, "{fmt:?}: left/right swapped?");
        // Level within 1 dB of the original's -9 dBFS RMS on both sides.
        for (d, o) in [(&dl, &ol), (&dr, &or)] {
            let db = 20.0 * (rms(&d[win.start + lag..win.end + lag]) / rms(&o[win.clone()])).log10();
            assert!(db.abs() < 1.0, "{fmt:?}: level off by {db} dB");
        }
        // The last 50 ms of the sound made it into the file.
        let tail = n - 2205 + lag..(n + lag).min(b.len());
        assert!(tail.len() > 2000, "{fmt:?}: tail cut short");
        for d in [&dl, &dr] {
            let r = rms(&d[tail.clone()]);
            assert!(r > 0.25, "{fmt:?}: tail RMS {r}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mp3_roundtrip() {
        lossy_roundtrip(SaveFormat::Mp3 { kbps: 192 });
    }

    #[test]
    fn vorbis_roundtrip() {
        lossy_roundtrip(SaveFormat::Vorbis { quality: 5 });
    }

    #[test]
    fn flac_roundtrip() {
        let dir = test_dir("flac");
        let a = two_tone();
        for (bits, tol) in [(16u8, 1e-4f32), (24, 1e-5)] {
            let p = dir.join(format!("t{bits}.flac"));
            save(&p, &a, SaveFormat::Flac { bits }).unwrap();
            assert!(!p.with_extension("fastedit-tmp").exists());
            let b = load(&p).unwrap();
            assert_eq!((b.rate(), b.channels(), b.len()), (44100, 2, a.len()), "{bits}-bit");
            for ch in 0..2 {
                let (o, d) = (channel(&a, ch), channel(&b, ch));
                let err = o.iter().zip(&d).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max);
                assert!(err < tol, "{bits}-bit ch {ch}: max error {err}");
            }
        }
        // Several parallel batches plus a short last frame.
        let long = Audio::from_planar(48000, vec![(0..300_001).map(|i| ((i % 977) as f32 / 977.0) - 0.5).collect()]);
        let p = dir.join("long.flac");
        save(&p, &long, SaveFormat::Flac { bits: 24 }).unwrap();
        let b = load(&p).unwrap();
        assert_eq!((b.rate(), b.channels(), b.len()), (48000, 1, long.len()));
        assert!((b.sample(0, 299_999) - long.sample(0, 299_999)).abs() < 1e-5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mp3_from_96k_surround() {
        let dir = test_dir("mp3-51");
        let n = 48000; // 0.5 s
        // 5.1 with a tone only in the centre channel: it must reach both sides.
        let chans: Vec<Vec<f32>> = (0..6)
            .map(|ch| {
                (0..n)
                    .map(|i| if ch == 2 { 0.5 * (std::f32::consts::TAU * 1000.0 * i as f32 / 96000.0).sin() } else { 0.0 })
                    .collect()
            })
            .collect();
        let a = Audio::from_planar(96000, chans);
        let p = dir.join("surround.mp3");
        save(&p, &a, SaveFormat::Mp3 { kbps: 320 }).unwrap();
        let b = load(&p).unwrap();
        assert_eq!(b.rate(), 48000);
        assert_eq!(b.channels(), 2);
        assert!(b.len() >= n / 2 && b.len() <= n / 2 + 4096, "length {}", b.len());
        let r = b.rms(0..b.len());
        assert!(r[0] > 0.05 && r[1] > 0.05, "centre missing: {r:?}");
        assert_eq!(crate::encode::mp3_rate(88200), 44100);
        assert_eq!(crate::encode::mp3_rate(192000), 48000);
        assert_eq!(crate::encode::mp3_rate(37800), 32000);
        assert_eq!(crate::encode::mp3_rate(22050), 22050);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_save_leaves_nothing() {
        let dir = test_dir("fail");
        let nine = Audio::silence(44100, 9, 100);
        let p = dir.join("nine.flac");
        assert!(matches!(save(&p, &nine, SaveFormat::Flac { bits: 24 }), Err(IoError::Encode(_))));
        assert!(matches!(save(&p, &two_tone(), SaveFormat::Mp3 { kbps: 100 }), Err(IoError::Encode(_))));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // Encoding succeeds but the final rename fails (target is a folder):
        // the temp file must still be cleaned up.
        let target = dir.join("folder");
        std::fs::create_dir(&target).unwrap();
        for fmt in [SaveFormat::Flac { bits: 16 }, SaveFormat::Mp3 { kbps: 128 }, SaveFormat::Vorbis { quality: 3 }] {
            assert!(save(&target, &two_tone(), fmt).is_err(), "{fmt:?}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "{fmt:?} left a temp file");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vorbis_surround_channel_order() {
        // Vorbis stores 5.1 as FL FC FR RL RR LFE; we hold WAV order
        // (FL FR FC LFE BL BR). Each channel must come back where it was.
        let dir = test_dir("vorbis-51");
        let n = 24000;
        let chans: Vec<Vec<f32>> = (0..6)
            .map(|c| (0..n).map(|i| 0.05 * (c + 1) as f32 * (i as f32 * 0.07).sin()).collect())
            .collect();
        let a = Audio::from_planar(48000, chans);
        let p = dir.join("s.ogg");
        save(&p, &a, SaveFormat::Vorbis { quality: 7 }).unwrap();
        let b = load(&p).unwrap();
        assert_eq!(b.channels(), 6);
        let (ra, rb) = (a.rms(0..n), b.rms(0..n));
        for c in [0, 1, 2, 4, 5] {
            // (LFE, channel 3, is band-limited by the encoder; skip its level.)
            let db = 20.0 * (rb[c] / ra[c]).log10();
            assert!(db.abs() < 1.0, "channel {c}: {ra:?} -> {rb:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `secs` of stereo (a chord, different in each channel, with a little
    /// noise so the encoders have work), sharing one block of storage.
    fn long_stereo(secs: usize) -> Audio {
        let rate = 44100;
        let n = crate::audio::BLOCK_FRAMES;
        let mut s = 0x2545_F491u32;
        let mut chan = |f: f32| -> Vec<f32> {
            (0..n)
                .map(|i| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    let t = i as f32 / rate as f32;
                    ((std::f32::consts::TAU * f * t).sin() + (std::f32::consts::TAU * f * 1.26 * t).sin()) * 0.3
                        + ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.05
                })
                .collect()
        };
        let block = Audio::from_planar(rate, vec![chan(220.0), chan(330.0)]);
        let mut a = Audio::empty(rate, 2);
        while a.len() < secs * rate as usize {
            a.insert(a.len(), &block);
        }
        a.crop(0..secs * rate as usize);
        a
    }

    const SAVE_FORMATS: [SaveFormat; 4] = [
        SaveFormat::Wav(WavFormat::Pcm16),
        SaveFormat::Flac { bits: 16 },
        SaveFormat::Mp3 { kbps: 128 },
        SaveFormat::Vorbis { quality: 3 },
    ];

    fn files_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    /// Cancelled before starting, a save creates nothing.
    #[test]
    fn save_cancelled_before_start_writes_nothing() {
        let dir = test_dir("save-precancel");
        let a = long_stereo(5);
        for fmt in SAVE_FORMATS {
            let p = Progress::new();
            p.cancel();
            let path = dir.join(format!("t.{}", fmt.extension()));
            let r = save_with(&path, &a, fmt, &p);
            assert!(matches!(r, Err(IoError::Cancelled)), "{fmt:?}: {r:?}");
            assert!(r.unwrap_err().is_cancelled());
            assert!(files_in(&dir).is_empty(), "{fmt:?} left {:?}", files_in(&dir));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancelled from another thread part way through, a save stops at once,
    /// removes its temp file and leaves an existing file as it was; with no
    /// existing file, nothing is left.
    #[test]
    fn save_cancelled_midway_leaves_the_destination_alone() {
        let dir = test_dir("save-cancel");
        let a = long_stereo(60);
        for fmt in SAVE_FORMATS {
            for existing in [true, false] {
                let path = dir.join(format!("t.{}", fmt.extension()));
                let old = b"the previous version of this file".to_vec();
                if existing {
                    std::fs::write(&path, &old).unwrap();
                }
                let p = Progress::new();
                let (q, a2, path2) = (p.clone(), a.clone(), path.clone());
                let worker = std::thread::spawn(move || save_with(&path2, &a2, fmt, &q));
                wait_for("the save to start", || p.done() > 0 || worker.is_finished());
                let at = p.fraction().unwrap();
                let t = Instant::now();
                p.cancel();
                let r = worker.join().unwrap();
                let took = t.elapsed();
                assert!(matches!(r, Err(IoError::Cancelled)), "{fmt:?}: {r:?} (cancelled at {at})");
                assert!(at < 1.0, "{fmt:?}: finished before the cancel");
                assert!(took < Duration::from_millis(1000), "{fmt:?}: took {took:?} to stop");
                assert!(!path.with_extension("fastedit-tmp").exists(), "{fmt:?}: temp file left");
                if existing {
                    assert_eq!(std::fs::read(&path).unwrap(), old, "{fmt:?}: destination changed");
                    assert_eq!(files_in(&dir), [path.file_name().unwrap().to_string_lossy()], "{fmt:?}");
                    std::fs::remove_file(&path).unwrap();
                } else {
                    assert!(files_in(&dir).is_empty(), "{fmt:?} left {:?}", files_in(&dir));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Progress counts every frame, never passes the total, ends complete,
    /// and the file is whole.
    #[test]
    fn save_and_load_progress_reaches_the_end() {
        let dir = test_dir("save-progress");
        let a = long_stereo(20);
        for fmt in SAVE_FORMATS {
            let path = dir.join(format!("t.{}", fmt.extension()));
            let p = Progress::new();
            let (r, between) = watched(&p, || save_with(&path, &a, fmt, &p));
            r.unwrap();
            assert_complete(&p, &format!("save {fmt:?}"));
            assert_eq!(p.total(), Some(a.len() as u64), "{fmt:?}");
            assert!(between > 0, "save {fmt:?}: never seen part way");
            assert!(!p.stage().is_empty());

            let p = Progress::new();
            let (b, _) = watched(&p, || load_with(&path, &p));
            let b = b.unwrap();
            assert_complete(&p, &format!("load {fmt:?}"));
            assert_eq!(p.stage(), "Decoding");
            assert!(b.len() + 16 >= a.len() && b.len() <= a.len() + 4096, "{fmt:?}: {} frames", b.len());
            if matches!(fmt, SaveFormat::Wav(_) | SaveFormat::Flac { .. }) {
                assert_eq!(b.len(), a.len(), "{fmt:?}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_cancels() {
        let dir = test_dir("load-cancel");
        let path = dir.join("long.wav");
        save(&path, &long_stereo(120), SaveFormat::Wav(WavFormat::Float32)).unwrap();
        // Before starting.
        let p = Progress::new();
        p.cancel();
        assert!(matches!(load_with(&path, &p), Err(IoError::Cancelled)));
        // Part way, from another thread.
        let p = Progress::new();
        let (q, path2) = (p.clone(), path.clone());
        let worker = std::thread::spawn(move || load_with(&path2, &q));
        wait_for("the load to start", || p.done() > 0 || worker.is_finished());
        let at = p.fraction().unwrap();
        let t = Instant::now();
        p.cancel();
        let r = worker.join().unwrap();
        assert!(matches!(r, Err(IoError::Cancelled)), "{:?} (cancelled at {at})", r.map(|a| a.len()));
        assert!(t.elapsed() < Duration::from_millis(1000), "took {:?}", t.elapsed());
        assert_eq!(IoError::Cancelled.to_string(), "Cancelled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Paused before it starts, a save waits without creating a file;
    /// paused part way it stops advancing; resumed, it finishes.
    #[test]
    fn save_pauses_and_resumes() {
        let dir = test_dir("save-pause");
        let a = long_stereo(60);
        let path = dir.join("t.mp3");
        let p = Progress::new();
        p.set_paused(true);
        let (q, a2, path2) = (p.clone(), a.clone(), path.clone());
        let worker = std::thread::spawn(move || save_with(&path2, &a2, SaveFormat::Mp3 { kbps: 128 }, &q));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(p.done(), 0);
        assert!(!worker.is_finished());
        assert!(files_in(&dir).is_empty(), "{:?}", files_in(&dir));
        p.set_paused(false);
        wait_for("the save to start", || p.done() > 0 || worker.is_finished());
        p.set_paused(true);
        std::thread::sleep(Duration::from_millis(100));
        let held = p.done();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(p.done(), held, "advanced while paused");
        assert!(!worker.is_finished(), "finished while paused");
        assert!(p.fraction().unwrap() < 1.0);
        p.set_paused(false);
        worker.join().unwrap().unwrap();
        assert_complete(&p, "paused save");
        assert!(load(&path).unwrap().len() >= a.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_keys() {
        assert_eq!(SaveFormat::ALL.len(), 17);
        for &f in SaveFormat::ALL {
            assert_eq!(SaveFormat::from_key(&f.key()), Some(f), "{}", f.key());
            assert!(f.same_family(f.extension()));
            assert!(!f.label().is_empty());
        }
        assert_eq!(SaveFormat::from_key("pcm16"), Some(SaveFormat::Wav(WavFormat::Pcm16)));
        assert_eq!(SaveFormat::from_key("pcm24"), Some(SaveFormat::Wav(WavFormat::Pcm24)));
        assert_eq!(SaveFormat::from_key("float32"), Some(SaveFormat::Wav(WavFormat::Float32)));
        assert_eq!(SaveFormat::from_key("mp3-192"), Some(SaveFormat::Mp3 { kbps: 192 }));
        assert_eq!(SaveFormat::from_key("flac24"), Some(SaveFormat::Flac { bits: 24 }));
        assert_eq!(SaveFormat::from_key("vorbis-5"), Some(SaveFormat::Vorbis { quality: 5 }));
        for bad in ["", "flac20", "mp3-100", "vorbis-11", "ogg", "mp3-"] {
            assert_eq!(SaveFormat::from_key(bad), None, "{bad}");
        }
        assert_eq!(SaveFormat::Mp3 { kbps: 192 }.label(), "MP3, 192 kbps");
        assert_eq!(SaveFormat::Flac { bits: 24 }.label(), "FLAC, 24-bit");
        assert_eq!(SaveFormat::Vorbis { quality: 5 }.label(), "Ogg Vorbis, quality 5");
        assert_eq!(SaveFormat::default(), SaveFormat::Wav(WavFormat::Pcm24));
        assert!(SaveFormat::Wav(WavFormat::Pcm16).same_family("WAVE"));
        assert!(SaveFormat::Vorbis { quality: 5 }.same_family("oga"));
        assert!(!SaveFormat::Mp3 { kbps: 128 }.same_family("wav"));
    }
}
