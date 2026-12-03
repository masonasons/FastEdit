//! Effects, generators and resampling give exactly the same audio when the
//! sound (and their output) lives in the disk cache as when it's in RAM.
//! The cache setting is process-wide, hence one test in its own binary.

use fastedit_core::audio::BLOCK_FRAMES;
use fastedit_core::{Audio, storage};

fn sound(frames: usize) -> Audio {
    let mut s = 0x2545_F491u32;
    let mut chan = |f: f32| -> Vec<f32> {
        (0..frames)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                0.4 * (i as f32 * f).sin() + 0.1 * ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5)
            })
            .collect()
    };
    Audio::from_planar(44100, vec![chan(0.03), chan(0.05)])
}

fn samples(a: &Audio) -> Vec<Vec<f32>> {
    (0..a.channels())
        .map(|c| {
            let mut v = vec![0.0; a.len()];
            a.read_channel(c, 0, &mut v);
            v
        })
        .collect()
}

/// Every effect over a range crossing a block boundary, every generator,
/// and Resample: (name, replaced range, samples).
fn render_all() -> Vec<(String, std::ops::Range<usize>, Vec<Vec<f32>>)> {
    let a = sound(BLOCK_FRAMES + 60_000);
    assert_eq!(a.on_disk(), storage::disk_cache_on());
    let range = BLOCK_FRAMES - 100_000..BLOCK_FRAMES + 50_000;
    let mut out = Vec::new();
    for e in fastedit_dsp::registry() {
        let r = fastedit_dsp::apply(*e, &e.defaults(), &a, range.clone());
        out.push((e.id().to_string(), r.replace, samples(&r.audio)));
    }
    for g in fastedit_dsp::generators() {
        let r = fastedit_dsp::generate(*g, &g.defaults(), 44100, 2, 100_000);
        out.push((g.id().to_string(), 0..0, samples(&r)));
    }
    let r = fastedit_dsp::resample_to(&a, 48000, &fastedit_core::Progress::none()).unwrap();
    out.push(("resample".into(), 0..0, samples(&r)));
    out
}

#[test]
fn rendering_is_the_same_from_the_disk_cache() {
    let dir = std::env::temp_dir().join(format!("fastedit-dsp-disk-test-{}", std::process::id()));
    storage::set_disk_cache(None).unwrap();
    let ram = render_all();
    storage::set_disk_cache(Some(&dir)).unwrap();
    let disk = render_all();
    storage::set_disk_cache(None).unwrap();
    assert_eq!(ram.len(), disk.len());
    for (r, d) in ram.iter().zip(&disk) {
        assert_eq!(r.0, d.0);
        assert_eq!(r.1, d.1, "{}: range", r.0);
        assert!(r.2 == d.2, "{}: output differs", r.0);
    }
    assert_eq!(storage::stats().disk_bytes, 0, "cache blocks still alive");
    assert!(!dir.read_dir().is_ok_and(|mut d| d.next().is_some()), "cache folder not emptied");
    let _ = std::fs::remove_dir_all(&dir);
}
