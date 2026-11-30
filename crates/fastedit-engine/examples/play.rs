//! Play a file on the default device and report progress.
//! `cargo run -p fastedit-engine --example play -- file.wav [seconds]`

use std::sync::Arc;
use std::time::{Duration, Instant};

use fastedit_engine::{Engine, State};

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: play <file> [seconds]");
    let secs: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(f64::INFINITY);
    let audio = fastedit_core::io::load(path.as_ref()).expect("load");
    let (rate, len) = (audio.rate(), audio.len());
    for (id, name) in fastedit_engine::hosts() {
        println!("host {id}: {name}");
        for (did, dname) in fastedit_engine::output_devices(Some(&id)) {
            println!("    {dname}  [{did}]");
        }
    }
    let mut en = Engine::new(Default::default()).expect("open device");
    println!("device: {} {} Hz {} ch; file {} Hz {} frames", en.device_name, en.device_rate, en.device_channels, rate, len);
    en.set_source(Arc::new(audio));
    en.play(0, 0..len, false);
    let t0 = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let ev = en.poll();
        println!("{:5.2}s  pos {:7.3}s  {:?}", t0.elapsed().as_secs_f64(), en.position() as f64 / rate as f64, en.state());
        if ev.fault || ev.device_error {
            println!("FAULT={} DEVICE_ERROR={}", ev.fault, ev.device_error);
            std::process::exit(1);
        }
        if en.state() == State::Stopped || t0.elapsed().as_secs_f64() >= secs {
            break;
        }
    }
}
