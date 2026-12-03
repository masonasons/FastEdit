//! Save a plugin's settings as a preset file in a temporary folder, change
//! them (another program, or a parameter), load the file back and check the
//! settings return. Also lists the file among the plugin's presets.
//!
//! cargo run -p fastedit-plugins --example preset_roundtrip -- <module>

use std::path::PathBuf;

use fastedit_plugins::{Plugin, PresetKind};

fn main() {
    let path = PathBuf::from(std::env::args().nth(1).expect("a plugin module"));
    let dir = std::env::temp_dir().join(format!("fastedit-preset-roundtrip-{}", std::process::id()));
    let found = fastedit_plugins::scan_one(&path).expect("scan");
    for desc in found {
        println!("-- {}", desc.label());
        let mut p = Plugin::load(&desc, 44100.0, 1024, 2).expect("load");
        let Some(x) = p.params().iter().find(|x| !x.hidden && !x.read_only && x.steps == 0).cloned() else {
            println!("   no continuous parameter to check with");
            continue;
        };
        let text = |p: &mut Plugin| {
            let v = p.value(x.id);
            format!("{} ({v:.4})", p.value_text(x.id, v))
        };
        p.set_value(x.id, x.min + (x.max - x.min) * 0.3);
        let saved = text(&mut p);
        let file = p.save_preset(Some(&dir), "Round Trip").expect("save");
        println!("   saved {} at {}: {} bytes", x.name, file.display(), std::fs::metadata(&file).map_or(0, |m| m.len()));
        p.set_value(x.id, x.min + (x.max - x.min) * 0.8);
        let changed = text(&mut p);
        let listed = p.presets(std::slice::from_ref(&dir));
        let mine = listed.iter().find(|q| q.kind == PresetKind::File(file.clone()));
        println!("   listed among {} presets: {}", listed.len(), mine.map_or("NO".into(), |q| format!("as {:?}", q.name)));
        p.load_preset_file(&file).expect("load preset");
        let back = text(&mut p);
        println!("   {}: saved {saved}, changed to {changed}, after loading {back} -> {}", x.name, if back == saved { "OK" } else { "MISMATCH" });
        drop(p);
        // A fresh instance loading the file.
        let mut q = Plugin::load(&desc, 44100.0, 1024, 2).expect("load");
        q.load_preset_file(&file).expect("load preset");
        println!("   fresh instance after loading: {}", text(&mut q));
    }
    let _ = std::fs::remove_dir_all(&dir);
    fastedit_plugins::shutdown();
}
