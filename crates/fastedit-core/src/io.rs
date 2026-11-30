//! Loading (anything Symphonia decodes) and saving (WAV for now).

use std::fmt;
use std::fs::File;
use std::path::Path;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::audio::{Audio, AudioBuilder};

#[derive(Debug)]
pub enum IoError {
    Io(std::io::Error),
    Unsupported(String),
    Decode(String),
    Encode(String),
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IoError::Io(e) => write!(f, "{e}"),
            IoError::Unsupported(s) => write!(f, "Unsupported file: {s}"),
            IoError::Decode(s) => write!(f, "Could not decode audio: {s}"),
            IoError::Encode(s) => write!(f, "Could not write audio: {s}"),
        }
    }
}

impl std::error::Error for IoError {}

impl From<std::io::Error> for IoError {
    fn from(e: std::io::Error) -> Self {
        IoError::Io(e)
    }
}

/// File-open filter string for native dialogs (wxWidgets wildcard syntax).
pub const OPEN_WILDCARD: &str = "Audio files|*.wav;*.wave;*.flac;*.mp3;*.ogg;*.oga;*.opus;*.m4a;*.mp4;*.aac;*.aif;*.aiff;*.caf;*.mka;*.webm|All files|*.*";

/// Decode an audio file into memory.
pub fn load(path: &Path) -> Result<Audio, IoError> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| IoError::Unsupported(e.to_string()))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| IoError::Unsupported("no audio track".into()))?;
    let track_id = track.id;
    let mut rate = track.codec_params.sample_rate;
    let mut channels = track.codec_params.channels.map(|c| c.count());
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| IoError::Unsupported(e.to_string()))?;

    let mut builder: Option<AudioBuilder> = None;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    loop {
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
    Ok(match builder {
        Some(b) => b.finish(),
        None => Audio::empty(rate, channels.unwrap_or(2).max(1)),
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

/// Write `audio` as a WAV file. 16-bit output gets TPDF dither.
pub fn save_wav(path: &Path, audio: &Audio, format: WavFormat) -> Result<(), IoError> {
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
    // Write to a temp file then rename, so a failed save never clobbers the original.
    let tmp = path.with_extension("fastedit-tmp");
    let enc = |e: hound::Error| IoError::Encode(e.to_string());
    {
        let mut w = hound::WavWriter::create(&tmp, spec).map_err(enc)?;
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut noise = || {
            // xorshift; two uniform variates -> triangular dither in LSBs.
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng >> 40) as f32 / (1u64 << 24) as f32
        };
        let mut err: Option<hound::Error> = None;
        audio.for_each_chunk(0..audio.len(), |_, chans| {
            if err.is_some() {
                return;
            }
            let n = chans[0].len();
            for i in 0..n {
                for c in chans {
                    let s = c[i];
                    let r = match format {
                        WavFormat::Float32 => w.write_sample(s),
                        WavFormat::Pcm24 => {
                            w.write_sample((s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32)
                        }
                        WavFormat::Pcm16 => {
                            let d = noise() - noise();
                            w.write_sample((s * 32767.0 + d).round().clamp(-32768.0, 32767.0) as i16)
                        }
                    };
                    if let Err(e) = r {
                        err = Some(e);
                        return;
                    }
                }
            }
        });
        if let Some(e) = err {
            let _ = std::fs::remove_file(&tmp);
            return Err(enc(e));
        }
        w.finalize().map_err(enc)?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
