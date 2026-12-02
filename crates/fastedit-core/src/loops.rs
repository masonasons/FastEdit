//! Loop points stored in sound files, so a loop set in one program plays in
//! another (samplers, game engines, trackers).
//!
//! - **WAV:** the `smpl` chunk's first loop (start and end sample; the end
//!   is inclusive there), as Sound Forge, Wavosaur and samplers write it.
//! - **FLAC:** the `LOOPSTART` and `LOOPLENGTH` (or `LOOPEND`) Vorbis
//!   comments, the convention game engines and looping tools use.
//!
//! Here a loop is `start..end` in frames, end exclusive.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// A loop region in frames, `start..end` (end exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopPoints {
    pub start: u64,
    pub end: u64,
}

impl LoopPoints {
    pub fn new(start: u64, end: u64) -> Option<Self> {
        (end > start).then_some(LoopPoints { start, end })
    }
}

/// The loop stored in the file at `path`, if it has one (WAV or FLAC).
pub fn read(path: &Path) -> Option<LoopPoints> {
    let mut f = File::open(path).ok()?;
    let mut magic = [0u8; 12];
    f.read_exact(&mut magic).ok()?;
    if &magic[0..4] == b"RIFF" && &magic[8..12] == b"WAVE" {
        read_wav(&mut f)
    } else if &magic[0..4] == b"fLaC" {
        f.seek(SeekFrom::Start(4)).ok()?;
        let comments = flac_comments(&mut f).ok()?;
        loop_from_comments(&comments)
    } else {
        None
    }
}

// ------------------------------------------------------------------- WAV

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Walk the RIFF chunks (after the 12-byte header) for `smpl`.
fn read_wav(f: &mut File) -> Option<LoopPoints> {
    let mut head = [0u8; 8];
    while f.read_exact(&mut head).is_ok() {
        let size = le32(&head[4..8]) as u64;
        if &head[0..4] == b"smpl" && size >= 36 {
            let mut body = vec![0u8; size.min(1 << 16) as usize];
            f.read_exact(&mut body).ok()?;
            let loops = le32(&body[28..32]);
            if loops == 0 || body.len() < 36 + 24 {
                return None;
            }
            let l = &body[36..60];
            let (start, end) = (le32(&l[8..12]) as u64, le32(&l[12..16]) as u64);
            return LoopPoints::new(start, end + 1);
        }
        // Chunks are padded to an even size.
        f.seek(SeekFrom::Current((size + (size & 1)) as i64)).ok()?;
    }
    None
}

/// The `smpl` chunk for `lp` (one forward loop, end inclusive).
fn smpl_chunk(lp: LoopPoints, rate: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(68);
    b.extend_from_slice(b"smpl");
    b.extend_from_slice(&60u32.to_le_bytes());
    let period_ns = if rate > 0 { 1_000_000_000 / rate } else { 0 };
    for v in [0u32, 0, period_ns, 60, 0, 0, 0, 1, 0] {
        // manufacturer, product, sample period, MIDI unity note (middle C),
        // pitch fraction, SMPTE format, SMPTE offset, loop count, sampler data
        b.extend_from_slice(&v.to_le_bytes());
    }
    let clamp = |v: u64| v.min(u32::MAX as u64) as u32;
    for v in [0u32, 0, clamp(lp.start), clamp(lp.end.saturating_sub(1)), 0, 0] {
        // cue id, type (forward), start, end (inclusive), fraction, play count (forever)
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

/// Add `lp` to a WAV file just written (which has no `smpl` chunk yet):
/// append the chunk and fix the RIFF size.
pub fn add_to_wav(path: &Path, lp: LoopPoints, rate: u32) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let len = f.seek(SeekFrom::End(0))?;
    if len & 1 == 1 {
        f.write_all(&[0])?;
    }
    f.write_all(&smpl_chunk(lp, rate))?;
    let riff = f.stream_position()? - 8;
    f.seek(SeekFrom::Start(4))?;
    f.write_all(&(riff.min(u32::MAX as u64) as u32).to_le_bytes())?;
    Ok(())
}

// ------------------------------------------------------------------ FLAC

/// One metadata block: type and body.
struct Block {
    kind: u8,
    body: Vec<u8>,
}

/// Read the metadata blocks after `fLaC` (the reader is just past it).
/// Leaves the reader at the first audio frame.
fn flac_blocks(f: &mut impl Read) -> io::Result<Vec<Block>> {
    let mut blocks = Vec::new();
    loop {
        let mut h = [0u8; 4];
        f.read_exact(&mut h)?;
        let last = h[0] & 0x80 != 0;
        let len = u32::from_be_bytes([0, h[1], h[2], h[3]]) as usize;
        let mut body = vec![0u8; len];
        f.read_exact(&mut body)?;
        blocks.push(Block { kind: h[0] & 0x7f, body });
        if last {
            return Ok(blocks);
        }
    }
}

const VORBIS_COMMENT: u8 = 4;

/// The `KEY=value` comments in a VORBIS_COMMENT block body.
fn parse_comments(b: &[u8]) -> Option<(String, Vec<String>)> {
    let vlen = le32(b.get(0..4)?) as usize;
    let vendor = String::from_utf8_lossy(b.get(4..4 + vlen)?).into_owned();
    let mut at = 4 + vlen;
    let n = le32(b.get(at..at + 4)?) as usize;
    at += 4;
    let mut out = Vec::new();
    for _ in 0..n {
        let len = le32(b.get(at..at + 4)?) as usize;
        at += 4;
        out.push(String::from_utf8_lossy(b.get(at..at + len)?).into_owned());
        at += len;
    }
    Some((vendor, out))
}

fn comments_body(vendor: &str, comments: &[String]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    b.extend_from_slice(vendor.as_bytes());
    b.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for c in comments {
        b.extend_from_slice(&(c.len() as u32).to_le_bytes());
        b.extend_from_slice(c.as_bytes());
    }
    b
}

fn flac_comments(f: &mut impl Read) -> io::Result<Vec<String>> {
    let blocks = flac_blocks(f)?;
    Ok(blocks
        .iter()
        .find(|b| b.kind == VORBIS_COMMENT)
        .and_then(|b| parse_comments(&b.body))
        .map(|(_, c)| c)
        .unwrap_or_default())
}

fn is_loop_tag(c: &str) -> bool {
    let key = c.split('=').next().unwrap_or("").to_ascii_uppercase();
    matches!(key.as_str(), "LOOPSTART" | "LOOPLENGTH" | "LOOPEND")
}

/// LOOPSTART with LOOPLENGTH (or LOOPEND) from `KEY=value` comments.
pub fn loop_from_comments(comments: &[String]) -> Option<LoopPoints> {
    let get = |k: &str| {
        comments.iter().find_map(|c| {
            let (key, v) = c.split_once('=')?;
            key.trim().eq_ignore_ascii_case(k).then(|| v.trim().parse::<u64>().ok()).flatten()
        })
    };
    let start = get("LOOPSTART")?;
    let end = match get("LOOPLENGTH") {
        Some(len) => start + len,
        None => get("LOOPEND")?,
    };
    LoopPoints::new(start, end)
}

/// Put `lp` into a FLAC file just written: its LOOPSTART / LOOPLENGTH
/// comments replace any others (a VORBIS_COMMENT block is added after
/// STREAMINFO if there isn't one). Rewrites the file beside itself.
pub fn add_to_flac(path: &Path, lp: LoopPoints) -> io::Result<()> {
    let mut src = io::BufReader::new(File::open(path)?);
    let mut magic = [0u8; 4];
    src.read_exact(&mut magic)?;
    if &magic != b"fLaC" {
        return Err(io::Error::other("not a FLAC file"));
    }
    let mut blocks = flac_blocks(&mut src)?;
    let tags = [format!("LOOPSTART={}", lp.start), format!("LOOPLENGTH={}", lp.end - lp.start)];
    match blocks.iter_mut().find(|b| b.kind == VORBIS_COMMENT) {
        Some(b) => {
            let (vendor, mut comments) = parse_comments(&b.body).unwrap_or_else(|| ("FastEdit".into(), Vec::new()));
            comments.retain(|c| !is_loop_tag(c));
            comments.extend(tags);
            b.body = comments_body(&vendor, &comments);
        }
        None => {
            let at = blocks.iter().position(|b| b.kind == 0).map_or(0, |i| i + 1);
            blocks.insert(at, Block { kind: VORBIS_COMMENT, body: comments_body("FastEdit", &tags) });
        }
    }
    let tmp = path.with_extension("fastedit-loop-tmp");
    let result = (|| {
        let mut out = io::BufWriter::new(File::create(&tmp)?);
        out.write_all(b"fLaC")?;
        let n = blocks.len();
        for (i, b) in blocks.iter().enumerate() {
            let len = b.body.len() as u32;
            let flag = if i + 1 == n { 0x80 } else { 0 };
            out.write_all(&[flag | b.kind, (len >> 16) as u8, (len >> 8) as u8, len as u8])?;
            out.write_all(&b.body)?;
        }
        io::copy(&mut src, &mut out)?;
        out.flush()?;
        drop(out);
        drop(src);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_give_loops() {
        let c = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(loop_from_comments(&c(&["LOOPSTART=100", "LOOPLENGTH=50"])), LoopPoints::new(100, 150));
        assert_eq!(loop_from_comments(&c(&["loopstart=10", "LoopEnd=40"])), LoopPoints::new(10, 40));
        assert_eq!(loop_from_comments(&c(&["TITLE=x"])), None);
        assert_eq!(loop_from_comments(&c(&["LOOPSTART=10", "LOOPLENGTH=0"])), None);
    }

    fn tone() -> crate::Audio {
        let n = 44100;
        let c: Vec<f32> = (0..n).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        crate::Audio::from_planar(44100, vec![c.clone(), c])
    }

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("fastedit-loops-{}-{name}", std::process::id()))
    }

    #[test]
    fn wav_and_flac_keep_their_loops_and_still_load() {
        use crate::io::{self, SaveFormat, WavFormat};
        let a = tone();
        let lp = LoopPoints::new(1000, 30_000);
        for (name, fmt) in [
            ("a.wav", SaveFormat::Wav(WavFormat::Pcm16)),
            ("b.wav", SaveFormat::Wav(WavFormat::Float32)),
            ("c.flac", SaveFormat::Flac { bits: 16 }),
            ("d.flac", SaveFormat::Flac { bits: 24 }),
        ] {
            let p = temp(name);
            io::save_with_loop(&p, &a, fmt, lp, &crate::Progress::none()).unwrap();
            assert_eq!(read(&p), lp, "{name}");
            let back = io::load(&p).unwrap();
            assert_eq!(back.len(), a.len(), "{name} decodes to the same length");
            // Saved without a loop: none read back.
            io::save(&p, &a, fmt).unwrap();
            assert_eq!(read(&p), None, "{name}");
            std::fs::remove_file(&p).unwrap();
        }
    }

    #[test]
    fn a_flac_loop_replaces_old_loop_tags() {
        let a = tone();
        let p = temp("e.flac");
        crate::io::save(&p, &a, crate::io::SaveFormat::Flac { bits: 16 }).unwrap();
        add_to_flac(&p, LoopPoints { start: 1, end: 5 }).unwrap();
        add_to_flac(&p, LoopPoints { start: 100, end: 200 }).unwrap();
        let mut f = File::open(&p).unwrap();
        f.seek(SeekFrom::Start(4)).unwrap();
        let comments = flac_comments(&mut f).unwrap();
        assert_eq!(comments.iter().filter(|c| is_loop_tag(c)).count(), 2);
        assert_eq!(read(&p), LoopPoints::new(100, 200));
        assert_eq!(crate::io::load(&p).unwrap().len(), a.len());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn smpl_chunk_layout() {
        let b = smpl_chunk(LoopPoints { start: 1000, end: 2000 }, 44100);
        assert_eq!(b.len(), 68);
        assert_eq!(&b[0..4], b"smpl");
        assert_eq!(le32(&b[4..8]), 60);
        assert_eq!(le32(&b[8 + 28..8 + 32]), 1, "one loop");
        assert_eq!(le32(&b[8 + 36 + 8..8 + 36 + 12]), 1000);
        assert_eq!(le32(&b[8 + 36 + 12..8 + 36 + 16]), 1999, "end inclusive");
    }
}
