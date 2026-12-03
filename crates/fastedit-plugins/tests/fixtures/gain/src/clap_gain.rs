//! The CLAP side.

use std::ffi::CStr;
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use clack_extensions::audio_ports::{
    AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts, PluginAudioPortsImpl,
};
use clack_extensions::latency::{PluginLatency, PluginLatencyImpl};
use clack_extensions::params::{
    ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, PluginAudioProcessorParams, PluginMainThreadParams,
    PluginParams,
};
use clack_extensions::preset_discovery::prelude::*;
use clack_extensions::preset_discovery::preset_data::{FileType, Flags, Location, LocationInfo};
use clack_extensions::state::{PluginState, PluginStateImpl};
use clack_plugin::entry::prelude::*;
use clack_plugin::events::event_types::ParamValueEvent;
use clack_plugin::events::spaces::CoreEventSpace;
use clack_plugin::prelude::*;
use clack_plugin::stream::{InputStream, OutputStream};

const GAIN: u32 = 1;
const MODE: u32 = 2;
const SECRET: u32 = 3;
/// A read-only meter: the last block's output peak, reported to the host
/// as an output event every block.
const PEAK: u32 = 4;
const MODES: [&str; 3] = ["Normal", "Invert", "Mute"];
const DELAY: usize = 64;

pub struct Gain;

pub struct Shared {
    gain: AtomicU64,
    mode: AtomicU32,
    peak: AtomicU64,
    /// Output delay in frames (and the reported latency).
    delay: usize,
}

impl Shared {
    fn new(delay: usize) -> Self {
        Shared { gain: AtomicU64::new(1.0f64.to_bits()), mode: AtomicU32::new(0), peak: AtomicU64::new(0), delay }
    }
    fn gain(&self) -> f64 {
        f64::from_bits(self.gain.load(Ordering::Relaxed))
    }
    fn set(&self, id: u32, v: f64) {
        match id {
            GAIN => self.gain.store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed),
            MODE => self.mode.store(v.round().clamp(0.0, 2.0) as u32, Ordering::Relaxed),
            _ => {}
        }
    }
    fn get(&self, id: u32) -> Option<f64> {
        match id {
            GAIN => Some(self.gain()),
            MODE => Some(self.mode.load(Ordering::Relaxed) as f64),
            SECRET => Some(0.0),
            PEAK => Some(f64::from_bits(self.peak.load(Ordering::Relaxed))),
            _ => None,
        }
    }
    fn handle(&self, events: &InputEvents) {
        for e in events {
            if let Some(CoreEventSpace::ParamValue(e)) = e.as_core_event()
                && let Some(id) = e.param_id()
            {
                self.set(id.get(), e.value());
            }
        }
    }
}

impl PluginShared<'_> for Shared {}

pub struct Main<'a> {
    shared: &'a Shared,
    host: HostMainThreadHandle<'a>,
}

impl<'a> PluginMainThread<'a, Shared> for Main<'a> {}

pub struct Proc<'a> {
    shared: &'a Shared,
    lines: Vec<Vec<f32>>,
    at: usize,
}

impl Plugin for Gain {
    type AudioProcessor<'a> = Proc<'a>;
    type Shared<'a> = Shared;
    type MainThread<'a> = Main<'a>;

    fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&Shared>) {
        builder
            .register::<PluginAudioPorts>()
            .register::<PluginParams>()
            .register::<PluginState>()
            .register::<PluginLatency>()
            .register::<PluginPresetLoad>();
    }
}

// --- presets ------------------------------------------------------------------
//
// Built in: "Quiet" (gain 0.25, for Test Gain), "Loud" (2.0, both gain
// plugins), "Late" (0.5, Test Delayed Gain only), and "Broken" (Test Gain;
// loading it fails through the host's on_error). Files: `.fegain` in the
// "Gain Presets" folder beside the module, one `name=gain` line per preset
// (a single line may leave the name out: the file's name is used).

const PRESETS: [(&CStr, &CStr, f64, &[&CStr]); 4] = [
    (c"Quiet", c"quiet", 0.25, &[c"org.fastedit.test.gain"]),
    (c"Loud", c"loud", 2.0, &[c"org.fastedit.test.gain", c"org.fastedit.test.delayed-gain"]),
    (c"Late", c"late", 0.5, &[c"org.fastedit.test.delayed-gain"]),
    (c"Broken", c"broken", f64::NAN, &[c"org.fastedit.test.gain"]),
];

fn clap_id(id: &CStr) -> UniversalPluginId<'_> {
    UniversalPluginId { abi: c"clap", id }
}

/// The `name=gain` lines of a preset file.
fn read_bank(path: &CStr) -> std::io::Result<Vec<(String, f64)>> {
    let path = path.to_str().map_err(|_| std::io::Error::other("not UTF-8"))?;
    let text = std::fs::read_to_string(path)?;
    let mut out = Vec::new();
    for l in text.lines().filter(|l| !l.trim().is_empty()) {
        let (name, g) = l.split_once('=').ok_or_else(|| std::io::Error::other("no ="))?;
        let g: f64 = g.trim().parse().map_err(|_| std::io::Error::other("bad gain"))?;
        out.push((name.trim().to_string(), g));
    }
    Ok(out)
}

impl PluginPresetLoadImpl for Main<'_> {
    fn load_from_location(&self, location: Location, load_key: Option<&CStr>) -> Result<(), PluginError> {
        let gain = match location {
            Location::Plugin => PRESETS.iter().find(|p| Some(p.1) == load_key).map(|p| p.2),
            Location::File { path } => read_bank(path).ok().and_then(|bank| match load_key {
                None => bank.first().map(|b| b.1),
                Some(k) => k.to_str().ok()?.parse::<usize>().ok().and_then(|i| bank.get(i)).map(|b| b.1),
            }),
        };
        let host = self.host.get_extension::<HostPresetLoad>();
        match gain.filter(|g| g.is_finite()) {
            Some(g) => {
                self.shared.set(GAIN, g);
                if let Some(h) = host {
                    h.loaded(&self.host, location, load_key);
                }
                Ok(())
            }
            None => {
                if let Some(h) = host {
                    h.on_error(&self.host, location, load_key, 0, Some(c"No such preset"));
                }
                Err(PluginError::Message("No such preset"))
            }
        }
    }
}

pub struct GainPresets;

impl<'a> ProviderImpl<'a> for GainPresets {
    fn get_metadata(&mut self, location: Location, receiver: &mut MetadataReceiver) -> Result<(), PluginError> {
        match location {
            Location::Plugin => {
                for (name, key, _, ids) in PRESETS {
                    let r = receiver.begin_preset(Some(name), Some(key))?;
                    r.set_flags(Flags::IS_FACTORY_CONTENT);
                    for id in ids {
                        r.add_plugin_id(clap_id(id));
                    }
                }
            }
            Location::File { path } => {
                let bank = read_bank(path)?;
                if let [(name, _)] = bank.as_slice() {
                    let name = std::ffi::CString::new(name.as_str())?;
                    let name = (!name.is_empty()).then_some(name.as_c_str());
                    receiver.begin_preset(name, None)?.add_plugin_id(clap_id(c"org.fastedit.test.gain"));
                } else {
                    for (i, (name, _)) in bank.iter().enumerate() {
                        let name = std::ffi::CString::new(name.as_str())?;
                        let key = std::ffi::CString::new(i.to_string())?;
                        receiver.begin_preset(Some(&name), Some(&key))?.add_plugin_id(clap_id(c"org.fastedit.test.gain"));
                    }
                }
            }
        }
        Ok(())
    }
}

pub struct PresetFactory {
    desc: ProviderDescriptor,
    /// "Gain Presets" beside the module.
    folder: Option<std::ffi::CString>,
}

impl PresetDiscoveryFactoryImpl for PresetFactory {
    fn provider_count(&self) -> u32 {
        1
    }

    fn provider_descriptor(&self, index: u32) -> Option<&ProviderDescriptor> {
        (index == 0).then_some(&self.desc)
    }

    fn create_provider<'a>(&'a self, indexer: IndexerInfo<'a>, provider_id: &CStr) -> Option<ProviderInstance<'a>> {
        if Some(provider_id) != self.desc.id() {
            return None;
        }
        Some(ProviderInstance::new(indexer, &self.desc, move |mut indexer| {
            indexer.declare_filetype(FileType {
                name: c"Gain preset",
                description: None,
                file_extension: Some(c"fegain"),
            })?;
            indexer.declare_location(LocationInfo {
                name: c"Built in",
                flags: Flags::IS_FACTORY_CONTENT,
                location: Location::Plugin,
            })?;
            if let Some(f) = &self.folder {
                indexer.declare_location(LocationInfo {
                    name: c"Gain Presets",
                    flags: Flags::IS_USER_CONTENT,
                    location: Location::File { path: f.as_c_str() },
                })?;
            }
            Ok(GainPresets)
        }))
    }
}

impl<'a> PluginAudioProcessor<'a, Shared, Main<'a>> for Proc<'a> {
    fn activate(
        _host: HostAudioProcessorHandle<'a>,
        _main: &Main<'a>,
        shared: &'a Shared,
        _config: PluginAudioConfiguration,
    ) -> Result<Self, PluginError> {
        Ok(Proc { shared, lines: vec![vec![0.0; shared.delay.max(1)]; 2], at: 0 })
    }

    fn process(&mut self, _process: Process, mut audio: Audio, events: Events) -> Result<ProcessStatus, PluginError> {
        // The host sends every change at time 0: take them all first.
        self.shared.handle(events.input);
        let g = self.shared.gain() as f32;
        let g = match self.shared.mode.load(Ordering::Relaxed) {
            1 => -g,
            2 => 0.0,
            _ => g,
        };
        let delay = self.shared.delay;
        let mut pair = audio.port_pair(0).ok_or(PluginError::Message("No ports"))?;
        let chans = pair.channels()?.into_f32().ok_or(PluginError::Message("Expected f32"))?;
        let mut next_at = self.at;
        let mut peak = 0.0f32;
        for (c, ch) in chans.into_iter().enumerate() {
            let (input, output): (Option<&[f32]>, &mut [f32]) = match ch {
                ChannelPair::InputOutput(i, o) => (Some(i), o),
                ChannelPair::InPlace(b) => (None, b),
                ChannelPair::OutputOnly(o) => {
                    o.fill(0.0);
                    continue;
                }
                ChannelPair::InputOnly(_) => continue,
            };
            if let Some(i) = input {
                output.copy_from_slice(i);
            }
            let Some(line) = self.lines.get_mut(c) else { continue };
            let mut at = self.at;
            for s in output.iter_mut() {
                let x = *s * g;
                if delay == 0 {
                    *s = x;
                } else {
                    *s = line[at];
                    line[at] = x;
                    at = (at + 1) % delay;
                }
                peak = peak.max(s.abs());
            }
            next_at = at;
        }
        self.at = next_at;
        self.shared.peak.store((peak as f64).to_bits(), Ordering::Relaxed);
        let _ = events.output.try_push(ParamValueEvent::new(0, ClapId::new(PEAK), Pckn::match_all(), peak as f64));
        Ok(ProcessStatus::Continue)
    }

    fn reset(&mut self) {
        for l in self.lines.iter_mut() {
            l.fill(0.0);
        }
        self.at = 0;
    }
}

impl PluginAudioProcessorParams for Proc<'_> {
    fn flush(&mut self, input: &InputEvents, _output: &mut OutputEvents) {
        self.shared.handle(input);
    }
}

impl PluginAudioPortsImpl for Main<'_> {
    fn count(&self, _is_input: bool) -> u32 {
        1
    }
    fn get(&self, index: u32, _is_input: bool, writer: &mut AudioPortInfoWriter) {
        if index == 0 {
            writer.set(&AudioPortInfo {
                id: ClapId::new(0),
                name: b"main",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            });
        }
    }
}

impl PluginLatencyImpl for Main<'_> {
    fn get(&self) -> u32 {
        self.shared.delay as u32
    }
}

impl PluginStateImpl for Main<'_> {
    fn save(&self, output: &mut OutputStream) -> Result<(), PluginError> {
        output.write_all(b"GAIN")?;
        output.write_all(&self.shared.gain().to_le_bytes())?;
        output.write_all(&self.shared.mode.load(Ordering::Relaxed).to_le_bytes())?;
        Ok(())
    }

    fn load(&self, input: &mut InputStream) -> Result<(), PluginError> {
        let mut buf = [0u8; 16];
        input.read_exact(&mut buf)?;
        if &buf[..4] != b"GAIN" {
            return Err(PluginError::Message("Not our state"));
        }
        self.shared.set(GAIN, f64::from_le_bytes(buf[4..12].try_into().unwrap()));
        self.shared.set(MODE, u32::from_le_bytes(buf[12..16].try_into().unwrap()) as f64);
        Ok(())
    }
}

impl PluginMainThreadParams for Main<'_> {
    fn count(&self) -> u32 {
        4
    }

    fn get_info(&self, index: u32, info: &mut ParamInfoWriter) {
        let auto = ParamInfoFlags::IS_AUTOMATABLE;
        let (id, name, module, min, max, default, flags): (u32, &[u8], &[u8], f64, f64, f64, ParamInfoFlags) = match index {
            0 => (GAIN, b"Gain", b"Main", 0.0, 2.0, 1.0, auto),
            1 => (MODE, b"Mode", b"Main", 0.0, 2.0, 0.0, auto | ParamInfoFlags::IS_STEPPED | ParamInfoFlags::IS_ENUM),
            2 => (SECRET, b"Secret", b"", 0.0, 1.0, 0.0, ParamInfoFlags::IS_HIDDEN),
            3 => (PEAK, b"Peak", b"Meters", 0.0, 1.0, 0.0, ParamInfoFlags::IS_READONLY),
            _ => return,
        };
        info.set(&ParamInfo {
            id: ClapId::new(id),
            flags,
            cookie: Default::default(),
            name,
            module,
            min_value: min,
            max_value: max,
            default_value: default,
        });
    }

    fn get_value(&self, id: ClapId) -> Option<f64> {
        self.shared.get(id.get())
    }

    fn value_to_text(&self, id: ClapId, value: f64, writer: &mut ParamDisplayWriter) -> std::fmt::Result {
        match id.get() {
            GAIN => write!(writer, "{}", crate::db_text(value)),
            MODE => write!(writer, "{}", MODES.get(value.round() as usize).ok_or(std::fmt::Error)?),
            _ => Err(std::fmt::Error),
        }
    }

    fn text_to_value(&self, id: ClapId, text: &CStr) -> Option<f64> {
        let text = text.to_str().ok()?;
        match id.get() {
            GAIN => crate::parse_db(text),
            MODE => MODES.iter().position(|m| m.eq_ignore_ascii_case(text.trim())).map(|i| i as f64),
            _ => None,
        }
    }

    fn flush(&self, input: &InputEvents, _output: &mut OutputEvents) {
        self.shared.handle(input);
    }
}

pub struct Factory {
    gain: PluginDescriptor,
    delayed: PluginDescriptor,
    synth: PluginDescriptor,
}

impl PluginFactoryImpl for Factory {
    fn plugin_count(&self) -> u32 {
        3
    }

    fn plugin_descriptor(&self, index: u32) -> Option<&PluginDescriptor> {
        [&self.gain, &self.delayed, &self.synth].get(index as usize).copied()
    }

    fn create_plugin<'a>(&'a self, host_info: HostInfo<'a>, plugin_id: &CStr) -> Option<PluginInstance<'a>> {
        let (desc, delay) = if Some(plugin_id) == self.gain.id() {
            (&self.gain, 0)
        } else if Some(plugin_id) == self.delayed.id() {
            (&self.delayed, DELAY)
        } else if Some(plugin_id) == self.synth.id() {
            (&self.synth, 0)
        } else {
            return None;
        };
        Some(PluginInstance::new::<Gain>(
            host_info,
            desc,
            move |_host| Ok(Shared::new(delay)),
            |host, shared| Ok(Main { shared, host }),
        ))
    }
}

pub struct GainEntry {
    factory: PluginFactoryWrapper<Factory>,
    presets: PresetDiscoveryFactoryWrapper<PresetFactory>,
}

impl Entry for GainEntry {
    fn new(bundle_path: Option<&CStr>) -> Result<Self, EntryLoadError> {
        let folder = bundle_path
            .and_then(|p| p.to_str().ok())
            .and_then(|p| std::path::Path::new(p).parent().map(|d| d.join("Gain Presets")))
            .and_then(|d| d.to_str().and_then(|s| std::ffi::CString::new(s).ok()));
        let presets = PresetDiscoveryFactoryWrapper::new(PresetFactory {
            desc: ProviderDescriptor::new("org.fastedit.test.presets", "Test Gain Presets").with_vendor("FastEdit Tests"),
            folder,
        });
        use clack_plugin::plugin::features::{AUDIO_EFFECT, INSTRUMENT, STEREO};
        let d = |id: &str, name: &str| {
            PluginDescriptor::new(id, name).with_vendor("FastEdit Tests").with_version("1.2.3")
        };
        Ok(GainEntry {
            factory: PluginFactoryWrapper::new(Factory {
                gain: d("org.fastedit.test.gain", "Test Gain").with_features([AUDIO_EFFECT, STEREO]),
                delayed: d("org.fastedit.test.delayed-gain", "Test Delayed Gain").with_features([AUDIO_EFFECT]),
                synth: d("org.fastedit.test.synth", "Test Synth").with_features([INSTRUMENT]),
            }),
            presets,
        })
    }

    fn declare_factories<'a>(&'a self, builder: &mut EntryFactories<'a>) {
        builder.register_factory(&self.factory).register_factory(&self.presets);
    }
}

clack_export_entry!(GainEntry);
