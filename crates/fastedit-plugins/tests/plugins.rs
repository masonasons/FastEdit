//! Real plugins, really loaded: the fixture in `tests/fixtures/gain` is built
//! (once per run, into its own target folder), copied to `Gain.clap`,
//! `Gain.vst3` and a `Bundle.vst3` bundle in a temporary folder, and then
//! scanned, loaded, played and rendered through this crate exactly as the
//! app will.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use fastedit_core::Audio;
use fastedit_dsp::{Processor, apply_processor};
use fastedit_plugins::{
    BuiltinPreset, Error, Format, Plugin, PluginDesc, Preset, PresetKind, ProcessMode, ScanCache, TailLength,
    find_modules, scan, scan_one, scan_with_command, vst3_binary,
};

const RATE: f64 = 44100.0;
const BLOCK: usize = 512;

// --- the fixture ------------------------------------------------------------

fn lib_name() -> &'static str {
    if cfg!(windows) {
        "fastedit_test_plugin.dll"
    } else if cfg!(target_os = "macos") {
        "libfastedit_test_plugin.dylib"
    } else {
        "libfastedit_test_plugin.so"
    }
}

/// Where a `.vst3` bundle keeps its library on this system.
fn bundle_binary(bundle: &Path) -> PathBuf {
    let c = bundle.join("Contents");
    let stem = bundle.file_stem().unwrap().to_string_lossy().into_owned();
    if cfg!(windows) {
        c.join("x86_64-win").join(bundle.file_name().unwrap())
    } else if cfg!(target_os = "macos") {
        c.join("MacOS").join(stem)
    } else {
        c.join(format!("{}-linux", std::env::consts::ARCH)).join(format!("{stem}.so"))
    }
}

/// Build the fixture and lay it out as plugins; returns the folder.
fn fixture() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        // Its own target folder: the cargo running these tests holds the
        // lock on the usual one.
        let target = tmp.join("plugin-fixture");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let st = Command::new(cargo)
            .current_dir(&root)
            .args(["build", "-p", "fastedit-test-plugin", "--target-dir"])
            .arg(&target)
            .status()
            .expect("run cargo to build the test plugin");
        assert!(st.success(), "building the test plugin failed");
        let lib = target.join("debug").join(lib_name());
        // Loaded libraries can't be deleted while loaded (Windows), so each
        // run gets its own folder; old ones are cleared when possible.
        if let Ok(rd) = std::fs::read_dir(&tmp) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("plugins-") {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let dir = tmp.join(format!("plugins-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Not a plugin")).unwrap();
        std::fs::write(dir.join("Not a plugin").join("readme.txt"), "hello").unwrap();
        std::fs::copy(&lib, dir.join("Gain.clap")).unwrap();
        std::fs::copy(&lib, dir.join("Gain.vst3")).unwrap();
        let b = bundle_binary(&dir.join("Bundle.vst3"));
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::copy(&lib, &b).unwrap();
        // The CLAP fixture's preset files (its provider declares this folder).
        let presets = dir.join("Gain Presets");
        std::fs::create_dir_all(presets.join("Soft")).unwrap();
        std::fs::write(presets.join("Soft").join("Half.fegain"), "=0.5\n").unwrap();
        std::fs::write(presets.join("Bank.fegain"), "Double=2\nTenth=0.1\n").unwrap();
        std::fs::write(presets.join("notes.txt"), "Not=1\n").unwrap();
        dir
    })
}

fn desc(module: &str, id_or_name: &str) -> PluginDesc {
    let path = fixture().join(module);
    scan_one(&path)
        .unwrap_or_else(|e| panic!("scanning {}: {e}", path.display()))
        .into_iter()
        .find(|d| d.id == id_or_name || d.name == id_or_name)
        .unwrap_or_else(|| panic!("{id_or_name} not in {module}"))
}

fn clap(id: &str, channels: usize) -> Plugin {
    Plugin::load(&desc("Gain.clap", id), RATE, BLOCK, channels).unwrap()
}

fn vst3(channels: usize) -> Plugin {
    Plugin::load(&desc("Gain.vst3", "Test Gain"), RATE, BLOCK, channels).unwrap()
}

const GAIN: u32 = 1;
const MODE: u32 = 2;
const SECRET: u32 = 3;
const PEAK: u32 = 4;

/// Centred stereo: the same 220 Hz sine at half scale in both channels
/// (CLAUDE.md: realistic input), `n` frames.
fn centred(n: usize) -> Vec<Vec<f32>> {
    let s: Vec<f32> =
        (0..n).map(|i| (std::f32::consts::TAU * 220.0 * i as f32 / RATE as f32).sin() * 0.5).collect();
    vec![s.clone(), s]
}

/// Process `chans` through `p` in uneven buffers (some longer than the
/// plugin's block, so they're split).
fn run(p: &mut dyn Processor, chans: &mut [Vec<f32>]) {
    const SIZES: [usize; 6] = [1, 300, 1500, 512, 77, 4096];
    let n = chans[0].len();
    let (mut at, mut k) = (0, 0);
    while at < n {
        let m = SIZES[k % SIZES.len()].min(n - at);
        k += 1;
        let mut bufs: Vec<&mut [f32]> = chans.iter_mut().map(|c| &mut c[at..at + m]).collect();
        p.process(at as u64, &mut bufs);
        at += m;
    }
}

fn assert_scaled(out: &[Vec<f32>], input: &[Vec<f32>], g: f32, what: &str) {
    for (c, (o, i)) in out.iter().zip(input).enumerate() {
        for (k, (a, b)) in o.iter().zip(i).enumerate() {
            assert!((a - b * g).abs() < 1e-6, "{what}: channel {c} frame {k}: {a} vs {}", b * g);
        }
    }
}

// --- CLAP -------------------------------------------------------------------

#[test]
fn clap_parameters_are_described() {
    let p = clap("org.fastedit.test.gain", 2);
    assert_eq!(p.desc().format, Format::Clap);
    let params = p.params();
    assert_eq!(params.len(), 4);
    let g = &params[0];
    assert_eq!((g.id, g.name.as_str(), g.group.as_str()), (GAIN, "Gain", "Main"));
    assert_eq!((g.min, g.max, g.default, g.steps, g.is_enum, g.hidden), (0.0, 2.0, 1.0, 0, false, false));
    let m = &params[1];
    assert_eq!((m.name.as_str(), m.steps, m.is_enum), ("Mode", 2, true));
    assert_eq!(m.step_value(1), 1.0);
    assert!(params[2].hidden);
    assert!(params[3].read_only && !params[3].hidden);
}

/// The other direction: the plugin reports a parameter itself (a meter)
/// from `process`; `poll` says so and `value` has it.
#[test]
fn clap_plugin_reported_values_reach_the_ui_side() {
    let mut p = clap("org.fastedit.test.gain", 2);
    p.set_value(GAIN, 0.5);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(4410);
    run(&mut proc, &mut b);
    let ev = p.poll();
    assert_eq!(ev.changed, vec![PEAK]);
    let peak = p.value(PEAK);
    assert!((peak - 0.25).abs() < 0.001, "{peak}");
}

/// Stereo at gain 0.5 (set before the processor exists, so delivered by a
/// main-thread flush), in buffers longer and shorter than the block.
#[test]
fn clap_processes_stereo_at_half_gain() {
    let mut p = clap("org.fastedit.test.gain", 2);
    p.set_value(GAIN, 0.5);
    assert_eq!(p.value(GAIN), 0.5);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    assert_eq!(proc.latency(), 0);
    let input = centred(44100);
    let mut out = input.clone();
    run(&mut proc, &mut out);
    assert_scaled(&out, &input, 0.5, "stereo");
    proc.stop();
}

/// Mono material through the stereo plugin, and four channels (the pair
/// processed, 2 and 3 passed through).
#[test]
fn clap_mono_and_surround_material() {
    let mut p = clap("org.fastedit.test.gain", 1);
    p.set_value(GAIN, 0.25);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let input = vec![centred(5000).remove(0)];
    let mut out = input.clone();
    run(&mut proc, &mut out);
    assert_scaled(&out, &input, 0.25, "mono");
    drop(proc);

    let mut p = clap("org.fastedit.test.gain", 4);
    p.set_value(GAIN, 2.0);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut input = centred(5000);
    input.extend(centred(5000));
    let mut out = input.clone();
    run(&mut proc, &mut out);
    assert_scaled(&out[..2], &input[..2], 2.0, "pair");
    assert_scaled(&out[2..], &input[2..], 1.0, "passed through");
}

/// The processor runs on its own thread (as on the audio thread); a value
/// set from this thread part way through takes effect at the next block.
#[test]
fn clap_param_change_mid_stream_through_the_queue() {
    let mut p = clap("org.fastedit.test.gain", 2);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Vec<Vec<f32>>>();
    let audio = std::thread::spawn(move || {
        for _ in 0..2 {
            go_rx.recv().unwrap();
            let mut b = centred(2000);
            run(&mut proc, &mut b);
            done_tx.send(b).unwrap();
        }
        proc.stop();
        proc
    });
    go_tx.send(()).unwrap();
    let first = done_rx.recv().unwrap();
    assert_scaled(&first, &centred(2000), 1.0, "before the change");
    p.set_value(GAIN, 0.25);
    // The UI side shows the new value at once, before it's been processed.
    assert_eq!(p.value(GAIN), 0.25);
    assert!(p.processor_in_use());
    go_tx.send(()).unwrap();
    let second = done_rx.recv().unwrap();
    assert_scaled(&second, &centred(2000), 0.25, "after the change");
    // Stopped on the audio thread, dropped here (as the engine's garbage
    // queue does): the plugin notices and can make another processor.
    let proc = audio.join().unwrap();
    assert!(matches!(p.processor(ProcessMode::Realtime), Err(Error::InUse)));
    drop(proc);
    assert!(!p.processor_in_use());
    p.poll();
    assert_eq!(p.value(GAIN), 0.25, "the plugin itself has the value");
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(1000);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(1000), 0.25, "next processor");
}

/// A value set while a processor exists but never runs again still reaches
/// the plugin once that processor is gone.
#[test]
fn clap_value_set_on_an_idle_processor_is_not_lost() {
    let mut p = clap("org.fastedit.test.gain", 2);
    let proc = p.processor(ProcessMode::Realtime).unwrap();
    p.set_value(GAIN, 0.75);
    drop(proc);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(600);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(600), 0.75, "after");
}

#[test]
fn clap_value_text_both_ways() {
    let mut p = clap("org.fastedit.test.gain", 2);
    assert_eq!(p.value_text(GAIN, 0.5), "-6.0 dB");
    assert_eq!(p.value_text(GAIN, 1.0), "0.0 dB");
    assert_eq!(p.value_text(MODE, 1.0), "Invert");
    // Nothing from the plugin: the number.
    assert_eq!(p.value_text(SECRET, 0.0), "0");
    let v = p.text_to_value(GAIN, "-6 dB").unwrap();
    assert!((v - 0.501).abs() < 0.001, "{v}");
    assert_eq!(p.text_to_value(MODE, "mute"), Some(2.0));
    assert_eq!(p.text_to_value(GAIN, "loud"), None);
}

#[test]
fn clap_state_round_trips() {
    let mut p = clap("org.fastedit.test.gain", 2);
    p.set_value(GAIN, 0.3);
    p.set_value(MODE, 1.0);
    let state = p.save_state().unwrap();
    drop(p);

    let mut q = clap("org.fastedit.test.gain", 2);
    assert_eq!(q.value(GAIN), 1.0);
    q.load_state(&state).unwrap();
    assert!((q.value(GAIN) - 0.3).abs() < 1e-12);
    assert_eq!(q.value(MODE), 1.0);
    // And it sounds like it: inverted, at 0.3.
    let mut proc = q.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(1000);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(1000), -0.3, "loaded state");
    drop(proc);
    assert!(q.load_state(b"rubbish").is_err());
}

/// Offline rendering through `apply_processor`: the delayed plugin reports
/// 64 frames of latency and the result lines up with the original.
#[test]
fn clap_offline_render_compensates_latency() {
    let mut p = clap("org.fastedit.test.delayed-gain", 2);
    p.set_value(GAIN, 0.5);
    let mut proc = p.processor(ProcessMode::Offline).unwrap();
    assert_eq!(proc.latency(), 64);
    assert_eq!(p.latency(), 64);
    assert_eq!(proc.tail(), TailLength::Frames(0));
    let mut l = vec![0.0f32; 30_000];
    l[12_345] = 0.8;
    let audio = Audio::from_planar(44100, vec![l.clone(), l]);
    let r = apply_processor(&mut proc, &audio, 1000..30_000, 0, &fastedit_dsp::Progress::none()).unwrap();
    assert_eq!(r.replace, 1000..30_000);
    assert_eq!(r.audio.len(), 29_000);
    for ch in 0..2 {
        assert!((r.audio.sample(ch, 12_345 - 1000) - 0.4).abs() < 1e-6, "channel {ch}");
        assert_eq!(r.audio.peak(0..r.audio.len())[ch], 0.4);
    }
    // apply_processor stopped it; it can go now and the plugin is free.
    drop(proc);
    assert!(p.processor(ProcessMode::Realtime).is_ok());
}

#[test]
fn clap_test_gain_renders_offline_at_half() {
    let mut p = clap("org.fastedit.test.gain", 2);
    p.set_value(GAIN, 0.5);
    let mut proc = p.processor(ProcessMode::Offline).unwrap();
    let input = centred(20_000);
    let audio = Audio::from_planar(44100, input.clone());
    let r = apply_processor(&mut proc, &audio, 0..20_000, 0, &fastedit_dsp::Progress::none()).unwrap();
    let out: Vec<Vec<f32>> = (0..2).map(|c| (0..20_000).map(|i| r.audio.sample(c, i)).collect()).collect();
    assert_scaled(&out, &input, 0.5, "offline");
}

#[test]
fn clap_editor_absent_and_poll_quiet() {
    let mut p = clap("org.fastedit.test.gain", 2);
    assert!(!p.has_editor());
    assert!(matches!(
        p.open_editor(fastedit_plugins::ParentWindow::X11(0)),
        Err(Error::NotSupported(_))
    ));
    assert_eq!(p.editor_size(), None);
    assert_eq!(p.poll(), Default::default());
}

// --- CLAP presets -----------------------------------------------------------

fn listed(presets: &[Preset]) -> Vec<(&str, &str)> {
    presets.iter().map(|p| (p.name.as_str(), p.category.as_str())).collect()
}

fn find<'a>(presets: &'a [Preset], name: &str) -> &'a Preset {
    presets.iter().find(|p| p.name == name).unwrap_or_else(|| panic!("no preset {name}: {presets:#?}"))
}

/// Preset discovery: the fixture's provider declares presets inside the
/// plugin and a folder of `.fegain` files; only those for this plugin are
/// listed, files with other extensions are never read, a file holding one
/// preset is named after the file, and the category says where each is.
#[test]
fn clap_presets_are_discovered() {
    let mut p = clap("org.fastedit.test.gain", 2);
    let presets = p.presets(&[]);
    assert_eq!(
        listed(&presets),
        [
            ("Quiet", "Built in"),
            ("Loud", "Built in"),
            ("Broken", "Built in"),
            ("Double", "Gain Presets/Bank"),
            ("Tenth", "Gain Presets/Bank"),
            ("Half", "Gain Presets/Soft"),
        ]
    );
    assert_eq!(
        find(&presets, "Quiet").kind,
        PresetKind::Builtin(BuiltinPreset::Clap { location_kind: 1, location: None, load_key: Some("quiet".into()) })
    );
    let PresetKind::Builtin(BuiltinPreset::Clap { location_kind: 0, location: Some(file), load_key: None }) =
        &find(&presets, "Half").kind
    else {
        panic!("{presets:#?}")
    };
    assert!(file.ends_with("Half.fegain"), "{file}");

    // The other plugin in the module: its own built-in ones only, and with
    // one location the category is left empty.
    let mut d = clap("org.fastedit.test.delayed-gain", 2);
    assert_eq!(listed(&d.presets(&[])), [("Loud", ""), ("Late", "")]);
}

/// Loading built-in and file presets through `preset-load`: the value
/// changes, `poll` reports it, and it's what the plugin then sounds like.
#[test]
fn clap_presets_load() {
    let mut p = clap("org.fastedit.test.gain", 2);
    let presets = p.presets(&[]);
    p.load_preset(find(&presets, "Quiet")).unwrap();
    let ev = p.poll();
    assert!(ev.changed.contains(&GAIN), "{ev:?}");
    assert_eq!(p.value(GAIN), 0.25);
    for (name, g) in [("Tenth", 0.1), ("Double", 2.0), ("Half", 0.5)] {
        p.load_preset(find(&presets, name)).unwrap();
        assert!(p.poll().changed.contains(&GAIN));
        assert_eq!(p.value(GAIN), g, "{name}");
    }
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(1000);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(1000), 0.5, "after loading Half");
    // While previewing: the running processor hears it at its next block.
    p.load_preset(find(&presets, "Quiet")).unwrap();
    let mut b = centred(1000);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(1000), 0.25, "Quiet while running");
    proc.stop();
    drop(proc);

    // The plugin says why through the host's on_error.
    let err = p.load_preset(find(&presets, "Broken")).unwrap_err();
    assert!(err.to_string().contains("No such preset"), "{err}");
    assert_eq!(p.value(GAIN), 0.25, "unchanged");
    // A preset that isn't CLAP's.
    let vst = Preset {
        name: "x".into(),
        category: String::new(),
        kind: PresetKind::Builtin(BuiltinPreset::Vst3Program { param: 0, index: 0, count: 1 }),
    };
    assert!(matches!(p.load_preset(&vst), Err(Error::NotSupported(_))));
    // A file that's gone.
    let gone = Preset {
        name: "Gone".into(),
        category: String::new(),
        kind: PresetKind::Builtin(BuiltinPreset::Clap {
            location_kind: 0,
            location: Some(fixture().join("missing.fegain").to_string_lossy().into_owned()),
            load_key: None,
        }),
    };
    assert!(p.load_preset(&gone).is_err());
}

// --- VST3 -------------------------------------------------------------------

#[test]
fn vst3_parameters_are_described() {
    let p = vst3(2);
    assert_eq!(p.desc().format, Format::Vst3);
    let params = p.params();
    assert_eq!(params.len(), 2);
    let g = &params[0];
    assert_eq!((g.id, g.name.as_str(), g.unit.as_str()), (0, "Gain", "dB"));
    assert_eq!((g.min, g.max, g.default), (0.0, 1.0, 0.5));
    assert!(params[1].read_only);
}

/// The component's output parameter changes (its meter) reach the
/// controller and the UI side.
#[test]
fn vst3_plugin_reported_values_reach_the_ui_side() {
    let mut p = vst3(2);
    p.set_value(0, 0.25);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(4410);
    run(&mut proc, &mut b);
    let ev = p.poll();
    assert_eq!(ev.changed, vec![1]);
    let peak = p.value(1);
    assert!((peak - 0.25).abs() < 0.001, "{peak}");
}

/// Normalised 0.25 is gain 0.5 in the fixture.
#[test]
fn vst3_processes_stereo_and_mono_at_half_gain() {
    for channels in [2, 1] {
        let mut p = vst3(channels);
        p.set_value(0, 0.25);
        assert_eq!(p.value(0), 0.25);
        let mut proc = p.processor(ProcessMode::Realtime).unwrap();
        let mut input = centred(20_000);
        input.truncate(channels);
        let mut out = input.clone();
        run(&mut proc, &mut out);
        assert_scaled(&out, &input, 0.5, &format!("{channels} channels"));
        proc.stop();
    }
}

#[test]
fn vst3_param_change_mid_stream_through_the_queue() {
    let mut p = vst3(2);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Vec<Vec<f32>>>();
    let audio = std::thread::spawn(move || {
        for _ in 0..2 {
            go_rx.recv().unwrap();
            let mut b = centred(2000);
            run(&mut proc, &mut b);
            done_tx.send(b).unwrap();
        }
        proc.stop();
    });
    go_tx.send(()).unwrap();
    assert_scaled(&done_rx.recv().unwrap(), &centred(2000), 1.0, "before");
    p.set_value(0, 0.125);
    go_tx.send(()).unwrap();
    assert_scaled(&done_rx.recv().unwrap(), &centred(2000), 0.25, "after");
    audio.join().unwrap();
    p.poll();
    assert!(!p.processor_in_use());
    // A new processor starts from the value the component last had.
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(700);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(700), 0.25, "next processor");
}

#[test]
fn vst3_value_text_both_ways() {
    let mut p = vst3(2);
    assert_eq!(p.value_text(0, 0.25), "-6.0 dB");
    let v = p.text_to_value(0, "-6.0 dB").unwrap();
    assert!((v - 0.2505).abs() < 0.001, "{v}");
    assert_eq!(p.text_to_value(0, "nonsense"), None);
}

#[test]
fn vst3_state_round_trips() {
    let mut p = vst3(2);
    p.set_value(0, 0.4);
    // The component hears about it through processing.
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(100);
    run(&mut proc, &mut b);
    proc.stop();
    drop(proc);
    let state = p.save_state().unwrap();
    assert!(state.starts_with(b"FEV3"));
    drop(p);

    let mut q = vst3(2);
    assert_eq!(q.value(0), 0.5);
    q.load_state(&state).unwrap();
    assert_eq!(q.value(0), 0.4, "the controller got the component's state");
    let mut proc = q.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(1000);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(1000), 0.8, "loaded state");
    drop(proc);
    assert!(q.load_state(b"FEV3\x01").is_err());
}

#[test]
fn vst3_offline_render() {
    let mut p = vst3(2);
    p.set_value(0, 0.25);
    let mut proc = p.processor(ProcessMode::Offline).unwrap();
    assert_eq!(proc.latency(), 0);
    let input = centred(10_000);
    let audio = Audio::from_planar(44100, input.clone());
    let r = apply_processor(&mut proc, &audio, 0..10_000, 0, &fastedit_dsp::Progress::none()).unwrap();
    let out: Vec<Vec<f32>> = (0..2).map(|c| (0..10_000).map(|i| r.audio.sample(c, i)).collect()).collect();
    assert_scaled(&out, &input, 0.5, "offline");
}

#[test]
fn vst3_bundle_loads_like_the_single_file() {
    let bundle = fixture().join("Bundle.vst3");
    assert_eq!(vst3_binary(&bundle), Some(bundle_binary(&bundle)));
    let d = desc("Bundle.vst3", "Test Gain");
    let mut p = Plugin::load(&d, RATE, BLOCK, 2).unwrap();
    p.set_value(0, 0.25);
    let mut proc = p.processor(ProcessMode::Realtime).unwrap();
    let mut b = centred(1000);
    run(&mut proc, &mut b);
    assert_scaled(&b, &centred(1000), 0.5, "bundle");
}

#[test]
fn vst3_editor_absent() {
    let mut p = vst3(2);
    // The fixture's controller has no view.
    let parent = if cfg!(windows) {
        fastedit_plugins::ParentWindow::Win32(std::ptr::null_mut())
    } else {
        fastedit_plugins::ParentWindow::Cocoa(std::ptr::null_mut())
    };
    assert!(matches!(p.open_editor(parent), Err(Error::NotSupported(_))));
}

// --- scanning ---------------------------------------------------------------

/// Every module in the folder, in this process: effects found, the
/// instruments in both factories left out, junk ignored.
#[test]
fn scan_finds_the_test_plugins_in_a_folder() {
    let dir = fixture();
    let modules = find_modules(&[dir.to_path_buf()]);
    assert_eq!(modules, vec![dir.join("Bundle.vst3"), dir.join("Gain.clap"), dir.join("Gain.vst3")]);
    let mut cache = ScanCache::default();
    let mut seen = Vec::new();
    let r = scan(&[dir.to_path_buf()], &mut cache, scan_one, |i, n, m| seen.push((i, n, m.to_path_buf())));
    assert_eq!(seen.len(), 3);
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    let labels: Vec<String> = r.plugins.iter().map(|d| d.label()).collect();
    assert_eq!(
        labels,
        ["Test Gain (VST3)", "Test Gain (CLAP)", "Test Delayed Gain (CLAP)", "Test Gain (VST3)"],
        "{:#?}",
        r.plugins
    );
    let gain = &r.plugins[1];
    assert_eq!((gain.id.as_str(), gain.vendor.as_str(), gain.version.as_str()), ("org.fastedit.test.gain", "FastEdit Tests", "1.2.3"));
    assert!(gain.is_effect);
    let v = &r.plugins[0];
    assert_eq!(v.id.len(), 32);
    assert_eq!(v.features, ["Fx", "Dynamics"]);
    assert!(v.is_effect);
    // A second scan comes from the cache.
    let again = scan(&[dir.to_path_buf()], &mut cache, |_| panic!("loaded again"), |_, _, _| {});
    assert_eq!(again.plugins, r.plugins);
}

/// The child-process side, run by the tests below: this test binary, asked
/// to run only this (ignored) test with FASTEDIT_TEST_SCAN set, behaves as
/// `fastedit --scan-plugin <path>` would.
#[test]
#[ignore = "run as a child process by scan_in_a_child_process"]
fn child_scan_entry() {
    let Some(path) = std::env::var_os("FASTEDIT_TEST_SCAN") else { return };
    match std::env::var("FASTEDIT_TEST_MODE").as_deref() {
        Ok("hang") => std::thread::sleep(Duration::from_secs(60)),
        // Dies without a result, as a crashing plugin would (a real access
        // violation could put up an error dialog on the desktop).
        Ok("crash") => std::process::exit(101),
        _ => {}
    }
    std::process::exit(fastedit_plugins::scan_child_main(Path::new(&path)));
}

fn child(path: &Path, mode: &str) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["child_scan_entry", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env("FASTEDIT_TEST_SCAN", path)
        .env("FASTEDIT_TEST_MODE", mode);
    c
}

#[test]
fn scan_in_a_child_process() {
    let clap = fixture().join("Gain.clap");
    let found = scan_with_command(child(&clap, ""), Duration::from_secs(60)).unwrap();
    let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["Test Gain", "Test Delayed Gain"]);
    // A failure inside the child comes back as its message.
    let err = scan_with_command(child(&fixture().join("Not a plugin"), ""), Duration::from_secs(60)).unwrap_err();
    assert!(err.to_string().contains("not a CLAP or VST3"), "{err}");
}

#[test]
fn a_hanging_or_crashing_child_is_reported() {
    let clap = fixture().join("Gain.clap");
    let t = std::time::Instant::now();
    let err = scan_with_command(child(&clap, "hang"), Duration::from_millis(1500)).unwrap_err();
    assert!(err.to_string().contains("took more than"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    let err = scan_with_command(child(&clap, "crash"), Duration::from_secs(60)).unwrap_err();
    assert!(err.to_string().contains("crashed"), "{err}");
}
