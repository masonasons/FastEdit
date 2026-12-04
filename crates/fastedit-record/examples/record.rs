//! Lists what can be recorded, or records some sources to a WAV file.
//!
//! ```text
//! cargo run -p fastedit-record --example record
//!     what this system supports, and every source with its id
//! cargo run -p fastedit-record --example record -- 10 out.wav system app:com.apple.Music
//!     record 10 seconds of those sources, mixed, to out.wav
//! options before the seconds: --rate 48000 (default 44100), --mono
//! ```
//!
//! Plain Rust (the WAV is written by hand), so it runs on every OS.

use std::io::Write;
use std::time::{Duration, Instant};

use fastedit_record::{Recorder, SourceId, sources, support};

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut rate = 44100u32;
    let mut channels = 2usize;
    while let Some(a) = args.first().cloned() {
        match a.as_str() {
            "--rate" if args.len() > 1 => {
                rate = args[1].parse().unwrap_or_else(|_| die("--rate takes a number of hertz"));
                args.drain(..2);
            }
            "--mono" => {
                channels = 1;
                args.remove(0);
            }
            _ => break,
        }
    }
    if args.is_empty() {
        list();
        return;
    }
    if args.len() < 3 {
        die("usage: record [--rate HZ] [--mono] SECONDS OUT.wav SOURCE-ID...");
    }
    let secs: f64 = args[0].parse().unwrap_or_else(|_| die("the first argument is the length in seconds"));
    let path = &args[1];
    let ids: Vec<SourceId> = args[2..].iter().map(|s| SourceId(s.clone())).collect();

    let (mut rec, problems) = Recorder::start(&ids, rate, channels).unwrap_or_else(|e| die(&e.to_string()));
    for p in problems {
        println!("Left out: {p}");
    }
    let ch = rec.channels();
    println!("Recording {secs} s at {} Hz, {ch} channel(s)...", rec.rate());
    let mut data: Vec<Vec<f32>> = vec![Vec::new(); ch];
    let start = Instant::now();
    let mut next_report = 1.0;
    let mut peak = 0f32;
    while start.elapsed().as_secs_f64() < secs {
        std::thread::sleep(Duration::from_millis(40));
        rec.read(&mut data);
        peak = peak.max(rec.take_peak());
        for p in rec.problems() {
            println!("Problem: {p}");
        }
        if start.elapsed().as_secs_f64() >= next_report {
            println!("{:.0} s, {} frames, peak {:.1} dB", next_report, data[0].len(), 20.0 * peak.max(1e-9).log10());
            next_report += 1.0;
            peak = 0.0;
        }
    }
    rec.stop();
    rec.read(&mut data);
    for p in rec.problems() {
        println!("Problem: {p}");
    }
    let frames = data[0].len();
    write_wav(path, rec.rate(), &data).unwrap_or_else(|e| die(&format!("{path} could not be written: {e}")));
    println!("Wrote {frames} frames ({:.2} s) to {path}.", frames as f64 / rec.rate() as f64);
}

fn list() {
    let s = support();
    let say = |what: &str, r: &Result<(), String>| match r {
        Ok(()) => println!("{what}: yes"),
        Err(why) => println!("{what}: no ({why})"),
    };
    say("Input devices", &s.devices);
    say("System audio", &s.system);
    say("Applications", &s.apps);
    match sources() {
        Ok(v) if v.is_empty() => println!("No sources right now."),
        Ok(v) => {
            println!();
            for src in v {
                let default = if src.default { " (default)" } else { "" };
                println!("{:?}: {}{default}\n    {}", src.kind, src.name, src.id.0);
            }
        }
        Err(e) => println!("The sources could not be listed: {e}"),
    }
}

/// 32-bit float WAV (WAVE_FORMAT_IEEE_FLOAT, with the `fact` chunk).
fn write_wav(path: &str, rate: u32, data: &[Vec<f32>]) -> std::io::Result<()> {
    let ch = data.len() as u16;
    let frames = data.first().map_or(0, Vec::len) as u32;
    let bytes = frames * ch as u32 * 4;
    let mut out = Vec::with_capacity(bytes as usize + 58);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(4 + (8 + 18) + (8 + 4) + 8 + bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&18u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    out.extend_from_slice(&ch.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * ch as u32 * 4).to_le_bytes());
    out.extend_from_slice(&(ch * 4).to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(b"fact");
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&frames.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    for f in 0..frames as usize {
        for c in data {
            out.extend_from_slice(&c[f].to_le_bytes());
        }
    }
    std::fs::File::create(path)?.write_all(&out)
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}
