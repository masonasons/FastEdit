//! Compressed-format encoders used by [`crate::io::save`]: FLAC (flacenc),
//! MP3 (LAME) and Ogg Vorbis (aoTuV libvorbis).
//!
//! All three stream: audio is read from the piece table a block at a time and
//! encoded data goes straight to the file, so an hour-long sound never needs
//! a second whole-file buffer.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::num::{NonZeroU8, NonZeroU32};
use std::path::Path;

use crate::audio::Audio;
use crate::io::{IoError, Tpdf};
use crate::progress::Progress;

fn enc(e: impl std::fmt::Display) -> IoError {
    IoError::Encode(e.to_string())
}

/// Reads an [`Audio`] front to back in fixed-size planar blocks.
pub(crate) struct BlockReader<'a> {
    audio: &'a Audio,
    pos: usize,
    bufs: Vec<Vec<f32>>,
}

impl<'a> BlockReader<'a> {
    pub(crate) fn new(audio: &'a Audio, block: usize) -> Self {
        Self { audio, pos: 0, bufs: vec![vec![0.0; block]; audio.channels()] }
    }

    /// The next block (one slice per channel), or `None` at the end.
    pub(crate) fn next_block(&mut self) -> Option<Vec<&[f32]>> {
        if self.pos >= self.audio.len() {
            return None;
        }
        let n = self.bufs[0].len().min(self.audio.len() - self.pos);
        let mut out: Vec<&mut [f32]> = self.bufs.iter_mut().map(|b| &mut b[..n]).collect();
        self.audio.read(self.pos, &mut out);
        self.pos += n;
        Some(self.bufs.iter().map(|b| &b[..n]).collect())
    }
}

// ---------------------------------------------------------------- FLAC

const FLAC_BLOCK: usize = 4096;

/// Write FLAC, 16-bit (TPDF dithered) or 24-bit (rounded). Frames are encoded
/// in parallel batches and written as they're done; STREAMINFO (which needs
/// the MD5 and frame sizes) is written as a placeholder and patched at the end.
pub(crate) fn write_flac(path: &Path, audio: &Audio, bits: u8, progress: &Progress) -> Result<(), IoError> {
    use flacenc::bitsink::MemSink;
    use flacenc::component::{BitRepr, Stream, StreamInfo};
    use flacenc::error::Verify;
    use flacenc::source::{Context, Fill, FrameBuf};

    if bits != 16 && bits != 24 {
        return Err(IoError::Encode(format!("FLAC can be saved as 16 or 24-bit, not {bits}-bit")));
    }
    let channels = audio.channels();
    if channels > 8 {
        return Err(IoError::Encode(format!("FLAC holds at most 8 channels; this sound has {channels}")));
    }
    let bits = bits as usize;
    let mut info = StreamInfo::new(audio.rate() as usize, channels, bits).map_err(enc)?;
    let mut config = flacenc::config::Encoder::default();
    config.multithread = false; // we parallelise frames ourselves
    let config = config.into_verified().map_err(|(_, e)| enc(e))?;

    let header = |info: &StreamInfo| -> Result<Vec<u8>, IoError> {
        let stream = Stream::with_stream_info(info.clone());
        let mut sink = MemSink::<u8>::new();
        stream.write(&mut sink).map_err(enc)?;
        Ok(sink.into_inner())
    };

    let mut file = BufWriter::new(File::create(path)?);
    file.write_all(&header(&info)?)?;

    let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(16);
    let batch = workers * 4;
    let mut bufs: Vec<FrameBuf> = (0..batch)
        .map(|_| FrameBuf::with_size(channels, FLAC_BLOCK))
        .collect::<Result<_, _>>()
        .map_err(enc)?;
    let mut md5 = Context::new(bits, channels);
    let mut reader = BlockReader::new(audio, FLAC_BLOCK);
    let mut interleaved: Vec<i32> = Vec::with_capacity(FLAC_BLOCK * channels);
    let mut dither = Tpdf::new();
    let scale = ((1i64 << (bits - 1)) - 1) as f32;
    let (lo, hi) = (-scale - 1.0, scale);
    let mut frame_no = 0usize;
    let (mut min_frame, mut max_frame) = (usize::MAX, 0usize);

    loop {
        // Fill a batch of frame buffers.
        let mut filled = 0;
        let mut batch_frames = 0;
        while filled < batch {
            progress.check()?;
            let Some(block) = reader.next_block() else { break };
            let n = block[0].len();
            batch_frames += n;
            interleaved.clear();
            for i in 0..n {
                for c in &block {
                    let s = c[i];
                    let v = if bits == 16 {
                        (s * scale + dither.next()).round().clamp(lo, hi)
                    } else {
                        (s.clamp(-1.0, 1.0) * scale).round()
                    };
                    interleaved.push(v as i32);
                }
            }
            bufs[filled].fill_interleaved(&interleaved).map_err(enc)?;
            md5.fill_interleaved(&interleaved).map_err(enc)?;
            filled += 1;
        }
        if filled == 0 {
            break;
        }

        // Encode them in parallel, then write in order.
        let per = filled.div_ceil(workers);
        let first = frame_no;
        let (config, info_ref) = (&config, &info);
        let encoded: Vec<Result<Vec<u8>, IoError>> = std::thread::scope(|s| {
            let handles: Vec<_> = bufs[..filled]
                .chunks(per)
                .enumerate()
                .map(|(k, chunk)| {
                    s.spawn(move || {
                        chunk
                            .iter()
                            .enumerate()
                            .map(|(j, fb)| {
                                let frame = flacenc::encode_fixed_size_frame(config, fb, first + k * per + j, info_ref)
                                    .map_err(enc)?;
                                let mut sink = MemSink::<u8>::with_capacity(frame.count_bits());
                                frame.write(&mut sink).map_err(enc)?;
                                Ok(sink.into_inner())
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_else(|_| vec![Err(IoError::Encode("FLAC encoder failed".into()))]))
                .collect()
        });
        for bytes in encoded {
            let bytes = bytes?;
            min_frame = min_frame.min(bytes.len());
            max_frame = max_frame.max(bytes.len());
            file.write_all(&bytes)?;
        }
        frame_no += filled;
        progress.advance(batch_frames as u64)?;
    }

    // Patch STREAMINFO now that the totals are known.
    info.set_block_sizes(FLAC_BLOCK, FLAC_BLOCK).map_err(enc)?;
    if frame_no > 0 {
        info.set_frame_sizes(min_frame, max_frame).map_err(enc)?;
    }
    info.set_total_samples(audio.len());
    info.set_md5_digest(&md5.md5_digest());
    let mut file = file.into_inner().map_err(|e| IoError::Io(e.into_error()))?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header(&info)?)?;
    file.sync_all()?;
    Ok(())
}

// ---------------------------------------------------------------- MP3

/// Sample rates LAME can write.
pub(crate) const MP3_RATES: [u32; 9] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];

/// Valid MP3 bitrates (kbps).
pub(crate) const MP3_KBPS: [u16; 16] = [8, 16, 24, 32, 40, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];

/// The rate an MP3 of audio at `rate` is written at: the same if LAME
/// supports it; 44.1 or 48 kHz (whichever family it's in) above 48 kHz;
/// otherwise the nearest supported rate.
pub(crate) fn mp3_rate(rate: u32) -> u32 {
    if MP3_RATES.contains(&rate) {
        rate
    } else if rate > 48000 {
        if rate.is_multiple_of(11025) { 44100 } else { 48000 }
    } else {
        *MP3_RATES.iter().min_by_key(|&&r| r.abs_diff(rate)).unwrap()
    }
}

/// Left/right weights for folding `channels` (WAV/WAVE_FORMAT_EXTENSIBLE
/// order) down to stereo. Centre goes to both sides at -3 dB, surrounds to
/// their side at -3 dB, LFE is dropped; each side is normalised so the sum
/// can't clip.
pub(crate) fn stereo_downmix(channels: usize) -> Vec<(f32, f32)> {
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    const C: (f32, f32) = (H, H);
    const L: (f32, f32) = (H, 0.0);
    const R: (f32, f32) = (0.0, H);
    const LFE: (f32, f32) = (0.0, 0.0);
    let front = [(1.0, 0.0), (0.0, 1.0)];
    let rest: Vec<(f32, f32)> = match channels {
        3 => vec![C],                         // FL FR FC
        4 => vec![L, R],                      // FL FR BL BR
        5 => vec![C, L, R],                   // FL FR FC BL BR
        6 => vec![C, LFE, L, R],              // 5.1
        7 => vec![C, LFE, C, L, R],           // 6.1: ... BC SL SR
        8 => vec![C, LFE, L, R, L, R],        // 7.1
        n => (2..n).map(|i| if i % 2 == 0 { L } else { R }).collect(),
    };
    let mut w: Vec<(f32, f32)> = front.into_iter().chain(rest).take(channels).collect();
    let (sl, sr) = w.iter().fold((0.0, 0.0), |(a, b), &(l, r)| (a + l, b + r));
    for (l, r) in &mut w {
        *l /= sl.max(1.0);
        *r /= sr.max(1.0);
    }
    w
}

/// Write a constant-bitrate MP3 with LAME (quality 2, like FastPlay). Rates
/// LAME can't write are resampled by LAME itself as it encodes; more than two
/// channels are folded down to stereo block by block.
pub(crate) fn write_mp3(path: &Path, audio: &Audio, kbps: u16, progress: &Progress) -> Result<(), IoError> {
    use mp3lame_encoder::{Bitrate, Builder, DualPcm, FlushGap, MonoPcm, Quality, VbrMode, max_required_buffer_size};

    let brate = match kbps {
        8 => Bitrate::Kbps8,
        16 => Bitrate::Kbps16,
        24 => Bitrate::Kbps24,
        32 => Bitrate::Kbps32,
        40 => Bitrate::Kbps40,
        48 => Bitrate::Kbps48,
        64 => Bitrate::Kbps64,
        80 => Bitrate::Kbps80,
        96 => Bitrate::Kbps96,
        112 => Bitrate::Kbps112,
        128 => Bitrate::Kbps128,
        160 => Bitrate::Kbps160,
        192 => Bitrate::Kbps192,
        224 => Bitrate::Kbps224,
        256 => Bitrate::Kbps256,
        320 => Bitrate::Kbps320,
        _ => return Err(IoError::Encode(format!("{kbps} kbps is not an MP3 bitrate"))),
    };
    let in_ch = audio.channels();
    let out_ch: u8 = if in_ch == 1 { 1 } else { 2 };
    let out_rate = mp3_rate(audio.rate());

    let mut b = Builder::new().ok_or_else(|| IoError::Encode("the MP3 encoder could not be started".into()))?;
    b.set_sample_rate(audio.rate()).map_err(enc)?;
    b.set_output_sample_rate(NonZeroU32::new(out_rate)).map_err(enc)?;
    b.set_num_channels(out_ch).map_err(enc)?;
    b.set_vbr_mode(VbrMode::Off).map_err(enc)?;
    b.set_brate(brate).map_err(enc)?;
    b.set_quality(Quality::NearBest).map_err(enc)?;
    b.set_to_write_vbr_tag(true).map_err(enc)?;
    let mut lame = b.build().map_err(enc)?;

    const BLOCK: usize = 8192;
    let mut file = BufWriter::new(File::create(path)?);
    let mut out: Vec<u8> = Vec::with_capacity(max_required_buffer_size(BLOCK));
    let weights = (in_ch > 2).then(|| stereo_downmix(in_ch));
    let (mut left, mut right) = (Vec::with_capacity(BLOCK), Vec::with_capacity(BLOCK));
    let mut reader = BlockReader::new(audio, BLOCK);
    while let Some(block) = reader.next_block() {
        let n = block[0].len();
        out.clear();
        out.reserve(max_required_buffer_size(n));
        if let Some(w) = &weights {
            left.clear();
            right.clear();
            for i in 0..n {
                let (mut l, mut r) = (0.0f32, 0.0f32);
                for (c, &(wl, wr)) in block.iter().zip(w) {
                    l += c[i] * wl;
                    r += c[i] * wr;
                }
                left.push(l);
                right.push(r);
            }
            lame.encode_to_vec(DualPcm { left: &left, right: &right }, &mut out).map_err(enc)?;
        } else if in_ch == 1 {
            lame.encode_to_vec(MonoPcm(block[0]), &mut out).map_err(enc)?;
        } else {
            lame.encode_to_vec(DualPcm { left: block[0], right: block[1] }, &mut out).map_err(enc)?;
        }
        file.write_all(&out)?;
        progress.advance(n as u64)?;
    }
    out.clear();
    out.reserve(max_required_buffer_size(BLOCK));
    lame.flush_to_vec::<FlushGap>(&mut out).map_err(enc)?;
    file.write_all(&out)?;

    // The LAME/Info frame at the start holds the length, encoder delay and
    // padding (for gapless players and accurate seeking).
    let mut file = file.into_inner().map_err(|e| IoError::Io(e.into_error()))?;
    out.clear();
    out.reserve(lame.lame_tag_size().max(1));
    if lame.lame_tag_encode_to_vec(&mut out).is_some() {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&out)?;
    }
    file.sync_all()?;
    Ok(())
}

// ---------------------------------------------------------------- Ogg Vorbis

/// Vorbis channel `i` takes our (WAV-order) channel `map[i]`: the inverse of
/// what Symphonia does on decode (Vorbis I spec, section 4.3.9).
pub(crate) fn vorbis_channel_source(channels: usize, i: usize) -> usize {
    match channels {
        3 => [0, 2, 1][i],
        5 => [0, 2, 1, 3, 4][i],
        6 => [0, 2, 1, 4, 5, 3][i],
        7 => [0, 2, 1, 5, 6, 4, 3][i],
        8 => [0, 2, 1, 6, 7, 4, 5, 3][i],
        _ => i,
    }
}

/// Write Ogg Vorbis in quality-VBR mode (`quality` 0..=10, like `oggenc -q`).
pub(crate) fn write_vorbis(path: &Path, audio: &Audio, quality: u8, progress: &Progress) -> Result<(), IoError> {
    use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};

    if quality > 10 {
        return Err(IoError::Encode(format!("Vorbis quality goes from 0 to 10, not {quality}")));
    }
    let channels = u8::try_from(audio.channels())
        .ok()
        .and_then(NonZeroU8::new)
        .ok_or_else(|| IoError::Encode(format!("Ogg Vorbis holds at most 255 channels; this sound has {}", audio.channels())))?;
    let rate = NonZeroU32::new(audio.rate()).ok_or_else(|| IoError::Encode("no sample rate".into()))?;
    // Ogg wants a random stream serial; it only has to be unique in the file.
    let serial = {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        ((t as u64 ^ (u64::from(std::process::id()) << 32)) as i32) & i32::MAX
    };

    let file = BufWriter::new(File::create(path)?);
    let mut builder = VorbisEncoderBuilder::new_with_serial(rate, channels, file, serial);
    builder.bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
        target_quality: f32::from(quality) / 10.0,
    });
    let mut encoder = builder.build().map_err(enc)?;
    let n_ch = audio.channels();
    let mut reader = BlockReader::new(audio, 4096);
    while let Some(block) = reader.next_block() {
        let ordered: Vec<&[f32]> = (0..n_ch).map(|i| block[vorbis_channel_source(n_ch, i)]).collect();
        encoder.encode_audio_block(&ordered).map_err(enc)?;
        progress.advance(block[0].len() as u64)?;
    }
    let file = encoder.finish().map_err(enc)?;
    let file = file.into_inner().map_err(|e| IoError::Io(e.into_error()))?;
    file.sync_all()?;
    Ok(())
}
