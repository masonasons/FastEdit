//! Open files through FastEdit's loader and print what came back.
//!
//! cargo run -p fastedit-core --example load_check -- <file>...

fn main() {
    for path in std::env::args().skip(1) {
        let t = std::time::Instant::now();
        match fastedit_core::io::load(std::path::Path::new(&path)) {
            Ok(a) => {
                let peak = a.peak(0..a.len()).into_iter().fold(0f32, f32::max);
                println!(
                    "{path}: {} Hz, {} ch, {} frames = {:.3} s, peak {peak:.3}, loaded in {} ms",
                    a.rate(),
                    a.channels(),
                    a.len(),
                    a.len() as f64 / a.rate() as f64,
                    t.elapsed().as_millis()
                );
            }
            Err(e) => println!("{path}: FAILED: {e}"),
        }
    }
}
