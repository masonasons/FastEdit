//! Opus: a Symphonia decoder on libopus (so `.opus`, Opus in `.ogg`,
//! `.webm` and `.mka` open through the normal loader: Symphonia's Ogg and
//! Matroska readers already hand over Opus packets, they just had nothing
//! to decode them) and an Ogg Opus encoder for saving.
//!
//! libopus 1.5 comes from `opusic-sys`, built statically from its bundled
//! source with CMake on every system.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::raw::c_int;
use std::path::Path;

use opusic_sys as ffi;
use symphonia::core::audio::{AsAudioBufferRef, AudioBuffer, AudioBufferRef, Channels, Signal, SignalSpec};
use symphonia::core::codecs::{
    CODEC_TYPE_OPUS, CodecDescriptor, CodecParameters, Decoder, DecoderOptions, FinalizeResult,
};
use symphonia::core::errors::{Error as SymError, Result as SymResult};
use symphonia::core::formats::Packet;

use crate::audio::Audio;
use crate::encode::{BlockReader, vorbis_channel_source};
use crate::io::IoError;
use crate::progress::Progress;

/// Opus always decodes at 48 kHz.
pub(crate) const OPUS_RATE: u32 = 48_000;
/// The longest Opus packet: 120 ms at 48 kHz.
const MAX_FRAME: usize = 5760;
/// The rates libopus encodes at directly; anything else is resampled to 48 kHz.
const ENCODE_RATES: [u32; 5] = [8000, 12000, 16000, 24000, 48000];
/// Bitrates offered when saving.
pub(crate) const OPUS_KBPS: [u16; 6] = [48, 64, 96, 128, 192, 256];

fn opus_error(code: c_int) -> String {
    // SAFETY: libopus returns a static, NUL-terminated string for any code.
    let s = unsafe { std::ffi::CStr::from_ptr(ffi::opus_strerror(code)) };
    s.to_string_lossy().into_owned()
}

/// What an `OpusHead` packet says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpusHead {
    pub channels: usize,
    pub pre_skip: u16,
    pub input_rate: u32,
    /// Q7.8 dB, to apply to the output.
    pub gain: i16,
    pub family: u8,
    pub streams: u8,
    pub coupled: u8,
    pub mapping: Vec<u8>,
}

impl OpusHead {
    pub(crate) fn parse(b: &[u8]) -> Option<OpusHead> {
        if b.len() < 19 || &b[..8] != b"OpusHead" || b[8] >> 4 != 0 {
            return None;
        }
        let channels = b[9] as usize;
        if channels == 0 {
            return None;
        }
        let pre_skip = u16::from_le_bytes([b[10], b[11]]);
        let input_rate = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        let gain = i16::from_le_bytes([b[16], b[17]]);
        let family = b[18];
        let (streams, coupled, mapping) = if family == 0 {
            if channels > 2 {
                return None;
            }
            (1, (channels == 2) as u8, (0..channels as u8).collect())
        } else {
            let (s, c) = (*b.get(19)?, *b.get(20)?);
            (s, c, b.get(21..21 + channels)?.to_vec())
        };
        Some(OpusHead { channels, pre_skip, input_rate, gain, family, streams, coupled, mapping })
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut v = b"OpusHead".to_vec();
        v.push(1);
        v.push(self.channels as u8);
        v.extend(self.pre_skip.to_le_bytes());
        v.extend(self.input_rate.to_le_bytes());
        v.extend(self.gain.to_le_bytes());
        v.push(self.family);
        if self.family != 0 {
            v.push(self.streams);
            v.push(self.coupled);
            v.extend(&self.mapping);
        }
        v
    }
}

/// The plane decoded channel `i` goes to: Vorbis order (mapping family 1)
/// to FastEdit's WAV order; families 0 and 255 are taken as they come.
fn plane_of(family: u8, channels: usize, i: usize) -> usize {
    if family == 1 { vorbis_channel_source(channels, i) } else { i }
}

/// WAV-order channel masks Symphonia uses, for 1–8 channels.
fn channel_mask(n: usize) -> Channels {
    use Channels as C;
    match n {
        1 => C::FRONT_LEFT,
        2 => C::FRONT_LEFT | C::FRONT_RIGHT,
        3 => C::FRONT_LEFT | C::FRONT_RIGHT | C::FRONT_CENTRE,
        4 => C::FRONT_LEFT | C::FRONT_RIGHT | C::REAR_LEFT | C::REAR_RIGHT,
        5 => C::FRONT_LEFT | C::FRONT_RIGHT | C::FRONT_CENTRE | C::REAR_LEFT | C::REAR_RIGHT,
        6 => C::FRONT_LEFT | C::FRONT_RIGHT | C::FRONT_CENTRE | C::LFE1 | C::REAR_LEFT | C::REAR_RIGHT,
        7 => C::FRONT_LEFT | C::FRONT_RIGHT | C::FRONT_CENTRE | C::LFE1 | C::REAR_CENTRE | C::SIDE_LEFT | C::SIDE_RIGHT,
        _ => {
            C::FRONT_LEFT
                | C::FRONT_RIGHT
                | C::FRONT_CENTRE
                | C::LFE1
                | C::REAR_LEFT
                | C::REAR_RIGHT
                | C::SIDE_LEFT
                | C::SIDE_RIGHT
        }
    }
}

// ------------------------------------------------------------------ decoder

enum DecState {
    One(*mut ffi::OpusDecoder),
    Multi(*mut ffi::OpusMSDecoder),
}

/// Symphonia's Opus decoder slot, filled by libopus.
pub(crate) struct OpusDecoder {
    params: CodecParameters,
    st: DecState,
    head: OpusHead,
    gain: f32,
    /// Pre-skip samples still to drop from the start (the encoder's
    /// lookahead). Symphonia's Ogg reader trims by granule positions only,
    /// not by the OpusHead pre-skip, so the decoder does it.
    skip: usize,
    pcm: Vec<f32>,
    buf: AudioBuffer<f32>,
}

// SAFETY: the libopus state is owned by this decoder and only used through
// `&mut self` (decode, reset); nothing else holds the pointer.
unsafe impl Send for OpusDecoder {}
unsafe impl Sync for OpusDecoder {}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: states created in try_new, destroyed once.
        unsafe {
            match self.st {
                DecState::One(p) => ffi::opus_decoder_destroy(p),
                DecState::Multi(p) => ffi::opus_multistream_decoder_destroy(p),
            }
        }
    }
}

fn unsupported(msg: &'static str) -> SymError {
    SymError::Unsupported(msg)
}

impl Decoder for OpusDecoder {
    fn try_new(params: &CodecParameters, _: &DecoderOptions) -> SymResult<Self> {
        let head = params
            .extra_data
            .as_deref()
            .and_then(OpusHead::parse)
            .ok_or_else(|| unsupported("opus: missing or unreadable OpusHead"))?;
        if head.channels > 255 || head.mapping.len() != head.channels {
            return Err(unsupported("opus: bad channel mapping"));
        }
        let mut err: c_int = 0;
        // SAFETY: creating libopus decoders with checked arguments; the
        // mapping table is `channels` bytes long.
        let st = unsafe {
            if head.family == 0 {
                let p = ffi::opus_decoder_create(OPUS_RATE as i32, head.channels as c_int, &mut err);
                if p.is_null() || err != ffi::OPUS_OK {
                    return Err(unsupported("opus: decoder could not start"));
                }
                DecState::One(p)
            } else {
                let p = ffi::opus_multistream_decoder_create(
                    OPUS_RATE as i32,
                    head.channels as c_int,
                    head.streams as c_int,
                    head.coupled as c_int,
                    head.mapping.as_ptr(),
                    &mut err,
                );
                if p.is_null() || err != ffi::OPUS_OK {
                    return Err(unsupported("opus: multichannel decoder could not start"));
                }
                DecState::Multi(p)
            }
        };
        let channels = params.channels.filter(|c| c.count() == head.channels).unwrap_or_else(|| channel_mask(head.channels));
        let spec = SignalSpec::new(OPUS_RATE, channels);
        let gain = 10f32.powf(f32::from(head.gain) / (20.0 * 256.0));
        Ok(OpusDecoder {
            params: params.clone(),
            st,
            pcm: vec![0.0; MAX_FRAME * head.channels],
            skip: usize::from(head.pre_skip),
            head,
            gain,
            buf: AudioBuffer::new(MAX_FRAME as u64, spec),
        })
    }

    fn supported_codecs() -> &'static [CodecDescriptor] {
        &[CodecDescriptor {
            codec: CODEC_TYPE_OPUS,
            short_name: "opus",
            long_name: "Opus (libopus)",
            inst_func: |p, o| Ok(Box::new(OpusDecoder::try_new(p, o)?)),
        }]
    }

    fn reset(&mut self) {
        // SAFETY: OPUS_RESET_STATE takes no argument.
        unsafe {
            match self.st {
                DecState::One(p) => {
                    ffi::opus_decoder_ctl(p, ffi::OPUS_RESET_STATE);
                }
                DecState::Multi(p) => {
                    ffi::opus_multistream_decoder_ctl(p, ffi::OPUS_RESET_STATE);
                }
            }
        }
    }

    fn codec_params(&self) -> &CodecParameters {
        &self.params
    }

    fn decode(&mut self, packet: &Packet) -> SymResult<AudioBufferRef<'_>> {
        self.buf.clear();
        let ch = self.head.channels;
        let data = packet.buf();
        // SAFETY: `pcm` holds MAX_FRAME frames of `ch` channels, which is
        // what we tell libopus it may write.
        let n = unsafe {
            match self.st {
                DecState::One(p) => ffi::opus_decode_float(
                    p,
                    data.as_ptr(),
                    data.len() as i32,
                    self.pcm.as_mut_ptr(),
                    MAX_FRAME as c_int,
                    0,
                ),
                DecState::Multi(p) => ffi::opus_multistream_decode_float(
                    p,
                    data.as_ptr(),
                    data.len() as i32,
                    self.pcm.as_mut_ptr(),
                    MAX_FRAME as c_int,
                    0,
                ),
            }
        };
        if n < 0 {
            return Err(SymError::DecodeError("opus: corrupt packet"));
        }
        let n = n as usize;
        self.buf.render_reserved(Some(n));
        let gain = self.gain;
        for c in 0..ch {
            let plane = plane_of(self.head.family, ch, c);
            let out = self.buf.chan_mut(plane);
            for (f, o) in out.iter_mut().take(n).enumerate() {
                *o = self.pcm[f * ch + c] * gain;
            }
        }
        // Gapless: drop what's left of the pre-skip, plus whatever the reader
        // marked (the end padding, when it can tell).
        let drop = self.skip.min(n);
        self.skip -= drop;
        self.buf.trim(drop + packet.trim_start() as usize, packet.trim_end() as usize);
        Ok(self.buf.as_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        Default::default()
    }

    fn last_decoded(&self) -> AudioBufferRef<'_> {
        self.buf.as_audio_buffer_ref()
    }
}

/// The true length (48 kHz frames) of an Ogg Opus file: its last page's
/// granule position less the pre-skip, which is how Opus marks the padding
/// at the end. None if it isn't Ogg Opus or the pages can't be read.
pub(crate) fn ogg_opus_length(path: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = File::open(path).ok()?;
    let mut head = vec![0u8; 512];
    let n = f.read(&mut head).ok()?;
    head.truncate(n);
    if head.len() < 28 || &head[..4] != b"OggS" {
        return None;
    }
    let serial = &head[14..18];
    let segments = head[26] as usize;
    let payload = 27 + segments;
    let opus = OpusHead::parse(head.get(payload..)?)?;
    // The last pages are in the tail.
    let len = f.metadata().ok()?.len();
    let tail_len = len.min(128 * 1024);
    f.seek(SeekFrom::Start(len - tail_len)).ok()?;
    let mut tail = vec![0u8; tail_len as usize];
    f.read_exact(&mut tail).ok()?;
    let mut granule = None;
    let mut i = 0;
    while i + 27 <= tail.len() {
        if &tail[i..i + 4] == b"OggS" && tail[i + 4] == 0 && &tail[i + 14..i + 18] == serial {
            let g = u64::from_le_bytes(tail[i + 6..i + 14].try_into().ok()?);
            // -1: no packet ends on this page.
            if g != u64::MAX {
                granule = Some(g);
            }
            i += 27;
        } else {
            i += 1;
        }
    }
    granule.map(|g| g.saturating_sub(u64::from(opus.pre_skip)))
}

// ------------------------------------------------------------------ encoder

enum EncState {
    One(*mut ffi::OpusEncoder),
    Multi(*mut ffi::OpusMSEncoder),
}

impl Drop for EncState {
    fn drop(&mut self) {
        // SAFETY: created in write_opus, destroyed once.
        unsafe {
            match *self {
                EncState::One(p) => ffi::opus_encoder_destroy(p),
                EncState::Multi(p) => ffi::opus_multistream_encoder_destroy(p),
            }
        }
    }
}

/// A random-ish Ogg stream serial (only has to be unique in the file).
fn serial() -> u32 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    (t as u64 ^ (u64::from(std::process::id()) << 32)) as u32
}

/// Write Ogg Opus at `kbps` (constrained VBR, libopus' default), 20 ms
/// frames. Rates Opus doesn't take are resampled to 48 kHz on the way;
/// up to 8 channels (more than two through libopus' surround encoder, in
/// Vorbis channel order). The pre-skip and the last page's granule position
/// are set so the file decodes to exactly the original length.
pub(crate) fn write_opus(path: &Path, audio: &Audio, kbps: u16, progress: &Progress) -> Result<(), IoError> {
    let enc_err = |s: String| IoError::Encode(s);
    let ch = audio.channels();
    if ch == 0 || ch > 8 {
        return Err(enc_err(format!("Ogg Opus holds 1 to 8 channels; this sound has {ch}")));
    }
    if !OPUS_KBPS.contains(&kbps) && !(6..=512).contains(&kbps) {
        return Err(enc_err(format!("{kbps} kbps isn't an Opus bitrate")));
    }
    let in_rate = audio.rate().max(1);
    let rate = if ENCODE_RATES.contains(&in_rate) { in_rate } else { OPUS_RATE };
    // Samples per 20 ms frame at the encoding rate; granules count at 48 kHz.
    let frame = (rate / 50) as usize;
    let per_frame_48 = 960u64;
    let to48 = |frames: u64| frames * u64::from(OPUS_RATE) / u64::from(rate);

    let mut err: c_int = 0;
    let mut head = OpusHead {
        channels: ch,
        pre_skip: 0,
        input_rate: audio.rate(),
        gain: 0,
        family: if ch <= 2 { 0 } else { 1 },
        streams: 1,
        coupled: (ch == 2) as u8,
        mapping: (0..ch as u8).collect(),
    };
    // SAFETY: creating libopus encoders with checked arguments; the
    // surround encoder fills `streams`, `coupled` and `ch` mapping bytes.
    let st = unsafe {
        if ch <= 2 {
            let p = ffi::opus_encoder_create(rate as i32, ch as c_int, ffi::OPUS_APPLICATION_AUDIO, &mut err);
            if p.is_null() || err != ffi::OPUS_OK {
                return Err(enc_err(format!("the Opus encoder could not start ({})", opus_error(err))));
            }
            EncState::One(p)
        } else {
            let (mut streams, mut coupled) = (0 as c_int, 0 as c_int);
            let mut mapping = vec![0u8; ch];
            let p = ffi::opus_multistream_surround_encoder_create(
                rate as i32,
                ch as c_int,
                1,
                &mut streams,
                &mut coupled,
                mapping.as_mut_ptr(),
                ffi::OPUS_APPLICATION_AUDIO,
                &mut err,
            );
            if p.is_null() || err != ffi::OPUS_OK {
                return Err(enc_err(format!("the Opus surround encoder could not start ({})", opus_error(err))));
            }
            head.streams = streams as u8;
            head.coupled = coupled as u8;
            head.mapping = mapping;
            EncState::Multi(p)
        }
    };
    let bitrate = i32::from(kbps) * 1000 * if ch > 2 { ch as i32 / 2 } else { 1 };
    let mut lookahead: i32 = 0;
    // SAFETY: documented CTLs with the argument types they take.
    unsafe {
        match st {
            EncState::One(p) => {
                ffi::opus_encoder_ctl(p, ffi::OPUS_SET_BITRATE_REQUEST, bitrate);
                ffi::opus_encoder_ctl(p, ffi::OPUS_GET_LOOKAHEAD_REQUEST, &mut lookahead as *mut i32);
            }
            EncState::Multi(p) => {
                ffi::opus_multistream_encoder_ctl(p, ffi::OPUS_SET_BITRATE_REQUEST, bitrate);
                ffi::opus_multistream_encoder_ctl(p, ffi::OPUS_GET_LOOKAHEAD_REQUEST, &mut lookahead as *mut i32);
            }
        }
    }
    let pre_skip_48 = to48(lookahead.max(0) as u64);
    head.pre_skip = pre_skip_48.min(u64::from(u16::MAX)) as u16;
    let total_48 = (audio.len() as u64 * u64::from(OPUS_RATE) + u64::from(in_rate) / 2) / u64::from(in_rate);
    // The encoding-rate frames the original audio becomes.
    let target = (audio.len() as u64 * u64::from(rate) + u64::from(in_rate) / 2) / u64::from(in_rate);

    let file = BufWriter::new(File::create(path)?);
    let mut w = ogg::PacketWriter::new(file);
    let serial = serial();
    let wr = |e: std::io::Error| IoError::Io(e);
    w.write_packet(head.to_bytes(), serial, ogg::PacketWriteEndInfo::EndPage, 0).map_err(wr)?;
    let vendor = b"FastEdit (libopus)";
    let mut tags = b"OpusTags".to_vec();
    tags.extend((vendor.len() as u32).to_le_bytes());
    tags.extend(vendor);
    tags.extend(0u32.to_le_bytes());
    w.write_packet(tags, serial, ogg::PacketWriteEndInfo::EndPage, 0).map_err(wr)?;

    let mut resampler = crate::resample::Resampler::new(f64::from(in_rate), f64::from(rate), ch);
    let mut pending: Vec<f32> = Vec::with_capacity((frame + crate::resample::CAP) * ch); // encoding-rate frames waiting
    let mut made: u64 = 0; // encoding-rate frames produced by the resampler (capped at target)
    let mut packets: u64 = 0;
    let mut packet = vec![0u8; 4000 * ch.max(2)];
    let mut interleaved: Vec<f32> = Vec::new();
    let mut scratch = vec![0f32; 1024 * ch];
    let total_packets_needed = (pre_skip_48 + total_48).div_ceil(per_frame_48);

    // Encode every full frame in `pending`; with `last`, the final one ends
    // the stream (granule = pre-skip + exact length).
    let mut encode_ready = |pending: &mut Vec<f32>, flush: bool, w: &mut ogg::PacketWriter<'_, BufWriter<File>>| -> Result<(), IoError> {
        loop {
            if pending.len() < frame * ch {
                if !flush || packets >= total_packets_needed {
                    return Ok(());
                }
                // Pad the end with silence to push the encoder's lookahead out.
                pending.resize(frame * ch, 0.0);
            }
            // SAFETY: one frame of `ch` interleaved channels in, at most
            // `packet.len()` bytes out.
            let n = unsafe {
                match st {
                    EncState::One(p) => ffi::opus_encode_float(p, pending.as_ptr(), frame as c_int, packet.as_mut_ptr(), packet.len() as i32),
                    EncState::Multi(p) => ffi::opus_multistream_encode_float(
                        p,
                        pending.as_ptr(),
                        frame as c_int,
                        packet.as_mut_ptr(),
                        packet.len() as i32,
                    ),
                }
            };
            if n < 0 {
                return Err(enc_err(format!("Opus encoding failed ({})", opus_error(n))));
            }
            pending.drain(..frame * ch);
            packets += 1;
            let last = flush && packets >= total_packets_needed;
            let granule = if last { pre_skip_48 + total_48 } else { packets * per_frame_48 };
            let end = if last { ogg::PacketWriteEndInfo::EndStream } else { ogg::PacketWriteEndInfo::NormalPacket };
            w.write_packet(packet[..n as usize].to_vec(), serial, end, granule).map_err(wr)?;
            if last {
                return Ok(());
            }
        }
    };

    let mut reader = BlockReader::new(audio, 4096);
    while let Some(block) = reader.next_block() {
        let n = block[0].len();
        // Interleave in the encoder's channel order (Vorbis order above stereo).
        interleaved.clear();
        for f in 0..n {
            for c in 0..ch {
                let src = if ch > 2 { vorbis_channel_source(ch, c) } else { c };
                interleaved.push(block[src][f]);
            }
        }
        let mut fed = 0;
        while fed < n {
            fed += resampler.push(&interleaved[fed * ch..]);
            loop {
                let got = resampler.pull(&mut scratch);
                if got == 0 {
                    break;
                }
                let keep = (got as u64).min(target.saturating_sub(made)) as usize;
                pending.extend_from_slice(&scratch[..keep * ch]);
                made += keep as u64;
                encode_ready(&mut pending, false, &mut w)?;
            }
        }
        progress.advance(n as u64)?;
    }
    // Drain the resampler's tail (only up to the original length).
    let zeros = vec![0f32; crate::resample::HALF * 2 * ch];
    while made < target {
        resampler.push(&zeros);
        let got = resampler.pull(&mut scratch);
        if got == 0 {
            break;
        }
        let keep = (got as u64).min(target - made) as usize;
        pending.extend_from_slice(&scratch[..keep * ch]);
        made += keep as u64;
    }
    encode_ready(&mut pending, true, &mut w)?;
    let mut file = w.into_inner();
    file.flush()?;
    let file = file.into_inner().map_err(|e| IoError::Io(e.into_error()))?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{SaveFormat, load, save};

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("fastedit-opus-{}-{name}", std::process::id()))
    }

    fn tone(rate: u32, secs: f32, freqs: &[f32]) -> Audio {
        let n = (rate as f32 * secs) as usize;
        let chans = freqs
            .iter()
            .map(|&f| (0..n).map(|i| if f == 0.0 { 0.0 } else { (std::f32::consts::TAU * f * i as f32 / rate as f32).sin() * 0.5 }).collect())
            .collect();
        Audio::from_planar(rate, chans)
    }

    fn samples(a: &Audio) -> Vec<Vec<f32>> {
        let mut v: Vec<Vec<f32>> = (0..a.channels()).map(|_| Vec::with_capacity(a.len())).collect();
        a.for_each_chunk(0..a.len(), |_, c| {
            for (d, s) in v.iter_mut().zip(c) {
                d.extend_from_slice(s);
            }
        });
        v
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    #[test]
    fn head_round_trips() {
        let h = OpusHead {
            channels: 6,
            pre_skip: 312,
            input_rate: 44100,
            gain: -256,
            family: 1,
            streams: 4,
            coupled: 2,
            mapping: vec![0, 4, 1, 2, 3, 5],
        };
        assert_eq!(OpusHead::parse(&h.to_bytes()), Some(h));
        assert_eq!(OpusHead::parse(b"OpusHeadx"), None);
    }

    #[test]
    fn stereo_at_48k_comes_back_the_same_length_and_sound() {
        let a = tone(48000, 2.0, &[440.0, 660.0]);
        let p = tmp("stereo.opus");
        save(&p, &a, SaveFormat::Opus { kbps: 128 }).unwrap();
        let b = load(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(b.rate(), 48000);
        assert_eq!(b.channels(), 2);
        assert_eq!(b.len(), a.len(), "gapless: exactly the original length");
        let (x, y) = (samples(&a), samples(&b));
        for c in 0..2 {
            // Lossy, but close: compare the middle (no start or end effects).
            let mid = 4800..b.len() - 4800;
            let err: Vec<f32> = x[c][mid.clone()].iter().zip(&y[c][mid.clone()]).map(|(p, q)| p - q).collect();
            let snr = 20.0 * (rms(&x[c][mid.clone()]) / rms(&err).max(1e-9)).log10();
            assert!(snr > 20.0, "channel {c}: {snr:.1} dB");
        }
    }

    #[test]
    fn other_rates_are_resampled_and_keep_their_length() {
        let a = tone(44100, 1.5, &[1000.0]);
        let p = tmp("mono.opus");
        save(&p, &a, SaveFormat::Opus { kbps: 64 }).unwrap();
        let b = load(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(b.channels(), 1);
        assert_eq!(b.rate(), 48000);
        assert_eq!(b.len(), (1.5 * 48000.0) as usize);
        let y = &samples(&b)[0];
        assert!((rms(&y[4800..y.len() - 4800]) - 0.3536).abs() < 0.03, "level kept");
    }

    #[test]
    fn surround_channels_stay_where_they_were() {
        // 5.1 (WAV order FL FR FC LFE BL BR): a tone only in the centre.
        let a = tone(48000, 1.0, &[0.0, 0.0, 500.0, 0.0, 0.0, 0.0]);
        let p = tmp("surround.opus");
        save(&p, &a, SaveFormat::Opus { kbps: 96 }).unwrap();
        let b = load(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(b.channels(), 6);
        let y = samples(&b);
        let level: Vec<f32> = y.iter().map(|c| rms(&c[4800..c.len() - 4800])).collect();
        assert!(level[2] > 0.25, "centre carries the tone: {level:?}");
        for (i, l) in level.iter().enumerate() {
            if i != 2 {
                assert!(*l < 0.05, "channel {i} stays quiet: {level:?}");
            }
        }
    }
}
