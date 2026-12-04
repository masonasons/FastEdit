//! Try recording without the app.
//!
//! cargo run -p fastedit-record --example record_check -- list
//! cargo run -p fastedit-record --example record_check -- rec <seconds> <out.wav> <source id>...
//! cargo run -p fastedit-record --example record_check -- tone <seconds> <out.wav>   (a quiet 440 Hz test file)

use std::io::Write;
use std::time::{Duration, Instant};

use fastedit_record::{Recorder, SourceId};

fn write_wav(path: &str, rate: u32, chans: &[Vec<f32>]) -> std::io::Result<()> {
    let ch = chans.len().max(1);
    let n = chans.first().map_or(0, Vec::len);
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let data = (n * ch * 4) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&3u16.to_le_bytes())?; // IEEE float
    f.write_all(&(ch as u16).to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * ch as u32 * 4).to_le_bytes())?;
    f.write_all(&((ch * 4) as u16).to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data.to_le_bytes())?;
    for i in 0..n {
        for c in chans {
            f.write_all(&c[i].to_le_bytes())?;
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("list") => {
            println!("{:?}", fastedit_record::support());
            match fastedit_record::sources() {
                Ok(v) => {
                    for s in v {
                        println!("{:?}\t{}\t{}{}", s.kind, s.name, s.id.0, if s.default { "\t(default)" } else { "" });
                    }
                }
                Err(e) => println!("error: {e}"),
            }
        }
        Some("tone") if args.len() == 3 => {
            let secs: f64 = args[1].parse().unwrap();
            let rate = 48000;
            let n = (secs * rate as f64) as usize;
            let s: Vec<f32> = (0..n).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.05).collect();
            write_wav(&args[2], rate, &[s.clone(), s]).unwrap();
        }
        Some("rec") if args.len() >= 4 => {
            let secs: f64 = args[1].parse().unwrap();
            let ids: Vec<SourceId> = args[3..].iter().map(|s| SourceId(s.clone())).collect();
            let rate = 48000;
            let (mut rec, problems) = match Recorder::start(&ids, rate, 2) {
                Ok(x) => x,
                Err(e) => {
                    println!("could not start: {e}");
                    return;
                }
            };
            for p in problems {
                println!("problem: {p}");
            }
            let mut chans = vec![Vec::new(), Vec::new()];
            let t = Instant::now();
            let mut peak = 0f32;
            while t.elapsed().as_secs_f64() < secs {
                std::thread::sleep(Duration::from_millis(40));
                rec.read(&mut chans);
                peak = peak.max(rec.take_peak());
                for p in rec.problems() {
                    println!("problem: {p}");
                }
            }
            rec.stop();
            rec.read(&mut chans);
            let n = chans[0].len();
            let loud = chans[0].iter().filter(|s| s.abs() > 0.001).count();
            println!(
                "recorded {n} frames ({:.2} s for {:.2} s of wall clock), peak {peak:.4}, {:.1}% of frames above -60 dB",
                n as f64 / rate as f64,
                t.elapsed().as_secs_f64(),
                100.0 * loud as f64 / n.max(1) as f64
            );
            write_wav(&args[2], rate, &chans).unwrap();
        }
        _ => println!("usage: list | rec <seconds> <out.wav> <source id>... | tone <seconds> <out.wav>"),
    }
}
