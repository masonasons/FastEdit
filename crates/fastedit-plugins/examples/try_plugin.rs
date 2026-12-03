//! Load real plugins without any UI and run audio through them, the way
//! the app does: scan in a child process, load, list the parameters with
//! the plugin's own text, change one, render a selection offline (with
//! latency and tail), and check the result.
//!
//! cargo run -p fastedit-plugins --example try_plugin -- <module.clap|.vst3>...
//! (no arguments: every module in the standard folders, which loads each
//! one in this process, so only use that on plugins you trust). On macOS
//! `"Audio Units"` tries every Audio Unit effect, and
//! `"Audio Units/aufx:dely:appl"` just Apple's AUDelay.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fastedit_core::{Audio, Progress};
use fastedit_plugins::{Plugin, ProcessMode, scan_child_main};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // This example is also its own scan child.
    if args.len() == 2 && args[0] == fastedit_plugins::SCAN_ARG {
        std::process::exit(scan_child_main(std::path::Path::new(&args[1])));
    }
    let modules: Vec<PathBuf> = if args.is_empty() {
        fastedit_plugins::find_modules(&fastedit_plugins::default_folders())
    } else {
        // "Audio Units" (macOS) stands for every Audio Unit effect.
        args.iter()
            .flat_map(|a| {
                let p = PathBuf::from(a);
                if a == fastedit_plugins::AU_FOLDER { fastedit_plugins::find_modules(&[p]) } else { vec![p] }
            })
            .collect()
    };
    let rate = 44_100;
    // Centred stereo: a 440 Hz tone, 3 s, then 1 s of silence for a tail.
    let n = rate as usize * 4;
    let tone: Vec<f32> = (0..n)
        .map(|i| if i < rate as usize * 3 { (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.3 } else { 0.0 })
        .collect();
    let audio = Audio::from_planar(rate, vec![tone.clone(), tone.clone()]);
    for m in modules {
        println!("== {}", m.display());
        let t = Instant::now();
        let found = match fastedit_plugins::scan_in_child(&m, Duration::from_secs(30)) {
            Ok(f) => f,
            Err(e) => {
                println!("   scan failed: {e}");
                continue;
            }
        };
        println!("   scanned in {} ms: {} plugin(s)", t.elapsed().as_millis(), found.len());
        for desc in found {
            println!("-- {} by {} (effect: {})", desc.label(), desc.vendor, desc.is_effect);
            let mut p = match Plugin::load(&desc, rate as f64, 1024, 2) {
                Ok(p) => p,
                Err(e) => {
                    println!("   load failed: {e}");
                    continue;
                }
            };
            let params: Vec<_> = p.params().iter().filter(|x| !x.hidden && !x.read_only && !x.bypass).cloned().collect();
            println!("   {} parameters shown ({} in all); editor: {}", params.len(), p.params().len(), p.has_editor());
            for x in params.iter().take(8) {
                let v = p.value(x.id);
                println!(
                    "   {}: {} [{}..{}, steps {}, unit {:?}]",
                    x.name,
                    p.value_text(x.id, v),
                    p.value_text(x.id, x.min),
                    p.value_text(x.id, x.max),
                    x.steps,
                    x.unit
                );
            }
            // Move the first continuous parameter and read it back.
            if let Some(x) = params.iter().find(|x| x.steps == 0) {
                let target = x.min + (x.max - x.min) * 0.75;
                p.set_value(x.id, target);
                let now = p.value(x.id);
                let text = p.value_text(x.id, now);
                println!("   set {} to 75%: reads {text}; parses back to {:?}", x.name, p.text_to_value(x.id, &text));
            }
            // Presets: the plugin's own and files for it; load the second
            // built-in one (the first is often the default) and a file.
            let presets = p.presets(&[]);
            let builtin: Vec<_> = presets.iter().filter(|x| matches!(x.kind, fastedit_plugins::PresetKind::Builtin(_))).collect();
            let files: Vec<_> = presets.iter().filter(|x| matches!(x.kind, fastedit_plugins::PresetKind::File(_))).collect();
            println!("   presets: {} built in, {} files", builtin.len(), files.len());
            for x in presets.iter().take(6) {
                println!("     {} [{}] {:?}", x.name, x.category, x.kind);
            }
            let watch = params.first().map(|x| x.id);
            let shown = |p: &mut Plugin| watch.map(|id| { let v = p.value(id); p.value_text(id, v) }).unwrap_or_default();
            for x in [builtin.get(1).or(builtin.first()), files.first()].into_iter().flatten() {
                let before = shown(&mut p);
                let r = p.load_preset(x);
                println!("   load {:?}: {r:?}; first param {before} -> {}", x.name, shown(&mut p));
            }
            let state = p.save_state().map(|s| s.len());
            println!("   state: {state:?} bytes");
            // A preset file of the format's own kind, saved and loaded back.
            let dir = std::env::temp_dir().join("fastedit-try-presets");
            match p.save_preset(Some(&dir), "FastEdit test") {
                Ok(f) => {
                    let r = p.load_preset_file(&f);
                    println!("   preset file {}: loads back {r:?}", f.display());
                    let _ = std::fs::remove_file(&f);
                }
                Err(e) => println!("   preset file: {e}"),
            }
            let mut proc = match p.processor(ProcessMode::Offline) {
                Ok(x) => x,
                Err(e) => {
                    println!("   processor failed: {e}");
                    continue;
                }
            };
            let tail = proc.tail().frames_or(rate as usize * 10);
            let t = Instant::now();
            let r = fastedit_dsp::apply_processor(&mut proc, &audio, rate as usize..rate as usize * 3, tail, &Progress::none());
            drop(proc);
            let Ok(r) = r else {
                println!("   cancelled?");
                continue;
            };
            let mut out = vec![Vec::new(); r.audio.channels()];
            r.audio.for_each_chunk(0..r.audio.len(), |_, c| {
                for (d, s) in out.iter_mut().zip(c) {
                    d.extend_from_slice(s);
                }
            });
            let finite = out.iter().all(|c| c.iter().all(|s| s.is_finite()));
            let peak = out.iter().flat_map(|c| c.iter()).fold(0f32, |a, s| a.max(s.abs()));
            let changed = out[0].iter().zip(&tone[rate as usize..]).any(|(a, b)| (a - b).abs() > 1e-4);
            println!(
                "   rendered {} frames (2 s selection + tail) in {} ms: finite {finite}, peak {peak:.3}, changed {changed}, replaces {:?}",
                r.audio.len(),
                t.elapsed().as_millis(),
                r.replace
            );
            // Deactivates now the processor is gone.
            p.poll();
            println!("   deactivated; unloading");
            drop(p);
            println!("   unloaded");
        }
    }
    fastedit_plugins::shutdown();
    println!("done");
}
