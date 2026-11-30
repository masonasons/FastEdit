//! List speech-to-audio backends and voices, and render a sentence.
//! `build.cmd run -p fastedit-speech --example synth`

fn main() {
    let speech = fastedit_speech::Speech::new();
    let backends = speech.synth_backends();
    println!("synthesis backends: {backends:?}");
    for b in &backends {
        match speech.synth_info(b) {
            Ok(info) => {
                println!("{b}: rate {:?}, pitch {:?}, {} voices", info.rate, info.pitch, info.voices.len());
                for v in info.voices.iter().take(5) {
                    println!("  {} {} {:?}", v.id, v.name, v.language);
                }
                match speech.synthesize(b, info.voices.first().map(|v| v.id), None, None, "Hello from FastEdit.") {
                    Ok((chans, rate)) => {
                        let peak = chans.iter().flatten().fold(0.0f32, |m, s| m.max(s.abs()));
                        println!(
                            "  rendered {} ch, {} Hz, {:.2} s, peak {:.3}",
                            chans.len(),
                            rate,
                            chans.first().map_or(0, Vec::len) as f64 / rate as f64,
                            peak
                        );
                    }
                    Err(e) => println!("  synthesis failed: {e}"),
                }
            }
            Err(e) => println!("{b}: {e}"),
        }
    }
}
