//! Speech and braille output, via [Prism](https://github.com/ethindp/prism)
//! (through the `prismer` bindings).
//!
//! Prism picks the best route on each platform: NVDA, JAWS, ZoomText, UI
//! Automation, OneCore or SAPI on Windows; VoiceOver or AVSpeech on macOS;
//! Speech Dispatcher or Orca on Linux. Text goes through `output`, so
//! braille displays get it as well as speech.
//!
//! When a screen reader starts or exits while FastEdit is running, Prism's
//! availability callback flags it and the next announcement re-picks the
//! best backend.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub use prismer;

/// How urgently to speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Interrupt whatever is being spoken (position updates while seeking).
    Interrupt,
    /// Queue after current speech.
    Queue,
}

pub struct Speech {
    prism: Option<&'static prismer::Prism>,
    backend: Option<prismer::Backend<'static>>,
    /// Set from Prism's polling thread when backend availability changes.
    dirty: Arc<AtomicBool>,
    enabled: bool,
    /// Backend chosen in settings; `None` = automatic.
    preferred: Option<String>,
}

impl Speech {
    pub fn new() -> Self {
        let dirty = Arc::new(AtomicBool::new(false));
        let flag = dirty.clone();
        // The context lives for the whole process; leaking it lets backends
        // borrow it for 'static without a self-referential struct.
        let prism = prismer::Prism::builder()
            .on_availability(move |_, _, _| flag.store(true, Ordering::Relaxed))
            .build()
            .ok()
            .map(|p| &*Box::leak(Box::new(p)));
        let backend = prism.and_then(|p| p.create_best().ok());
        Speech { prism, backend, dirty, enabled: true, preferred: None }
    }

    fn refresh(&mut self) {
        let Some(p) = self.prism else { return };
        // Drop the old backend before creating its replacement.
        self.backend = None;
        if let Some(name) = &self.preferred {
            if let Ok(b) = p.backend_id_by_name(name).and_then(|id| p.create(id)) {
                if b.initialize().is_ok() {
                    self.backend = Some(b);
                    return;
                }
            }
        }
        self.backend = p.create_best().ok();
    }

    /// Names of every backend Prism knows on this platform (not all may be
    /// running or installed).
    pub fn backends(&self) -> Vec<String> {
        let Some(p) = self.prism else { return Vec::new() };
        p.backend_ids().into_iter().filter_map(|id| p.backend_name(id)).collect()
    }

    /// Use a specific backend by name, or `None` for automatic. If the named
    /// backend can't start, automatic selection is used instead.
    pub fn set_backend(&mut self, name: Option<String>) {
        self.preferred = name;
        self.refresh();
    }

    /// The preferred backend, if one is set.
    pub fn preferred(&self) -> Option<&str> {
        self.preferred.as_deref()
    }

    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if !on {
            self.stop();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn speak(&mut self, text: &str, priority: Priority) {
        if !self.enabled || text.is_empty() {
            return;
        }
        if self.dirty.swap(false, Ordering::Relaxed) {
            self.refresh();
        }
        let interrupt = priority == Priority::Interrupt;
        let ok = self.backend.as_ref().is_some_and(|b| b.output(text, interrupt).is_ok());
        if !ok {
            // The backend may have gone away between polls; retry once.
            self.refresh();
            if let Some(b) = &self.backend {
                let _ = b.output(text, interrupt);
            }
        }
    }

    /// Shorthand for an interrupting announcement.
    pub fn say(&mut self, text: &str) {
        self.speak(text, Priority::Interrupt);
    }

    pub fn stop(&mut self) {
        if let Some(b) = &self.backend {
            let _ = b.stop();
        }
    }

    /// Name of the backend in use ("NVDA", "SAPI", ...).
    pub fn backend_name(&self) -> String {
        self.backend.as_ref().map_or_else(|| "none".into(), |b| b.name())
    }

    // ---- speech to audio (the Text to Speech generator) ----

    /// Open a backend by name for synthesis (not the announcement backend).
    fn synth_backend(&self, name: &str) -> Result<prismer::Backend<'static>, String> {
        let p = self.prism.ok_or("Speech is not available")?;
        let b = p.backend_id_by_name(name).and_then(|id| p.create(id)).map_err(|e| format!("{name}: {e}"))?;
        match b.initialize() {
            Ok(()) | Err(prismer::Error::AlreadyInitialized) => Ok(b),
            Err(e) => Err(format!("{name} could not start: {e}")),
        }
    }

    /// Backends on this system that can render speech to audio (SAPI,
    /// OneCore, AVSpeech, ...), as opposed to only speaking aloud.
    pub fn synth_backends(&self) -> Vec<String> {
        let Some(p) = self.prism else { return Vec::new() };
        p.backend_ids()
            .into_iter()
            .filter_map(|id| {
                let b = p.create(id).ok()?;
                b.supports(prismer::Features::SPEAK_TO_MEMORY).then(|| b.name())
            })
            .collect()
    }

    /// Voices a synthesis backend offers, plus its default rate and pitch
    /// (0..1) where it reports them.
    pub fn synth_info(&self, backend: &str) -> Result<SynthInfo, String> {
        let b = self.synth_backend(backend)?;
        Ok(SynthInfo {
            voices: b
                .voices()
                .unwrap_or_default()
                .into_iter()
                .map(|v| SynthVoice { id: v.id, name: v.name, language: v.language })
                .collect(),
            rate: b.rate().ok(),
            pitch: b.pitch().ok(),
        })
    }

    /// Render `text` to audio. Returns planar channels and the sample rate.
    /// `rate`/`pitch` are 0..1 (`None` leaves the voice's own setting).
    /// Blocks until synthesis finishes.
    pub fn synthesize(
        &self,
        backend: &str,
        voice: Option<usize>,
        rate: Option<f32>,
        pitch: Option<f32>,
        text: &str,
    ) -> Result<(Vec<Vec<f32>>, u32), String> {
        let b = self.synth_backend(backend)?;
        if let Some(v) = voice {
            b.set_voice(v).map_err(|e| format!("Could not select that voice: {e}"))?;
        }
        if let Some(r) = rate {
            let _ = b.set_rate(r.clamp(0.0, 1.0));
        }
        if let Some(p) = pitch {
            let _ = b.set_pitch(p.clamp(0.0, 1.0));
        }
        let mut interleaved: Vec<f32> = Vec::new();
        let mut format: Option<(usize, usize)> = None;
        b.speak_to_memory(text, |samples, channels, sample_rate| {
            format.get_or_insert((channels.max(1), sample_rate));
            interleaved.extend_from_slice(samples);
        })
        .map_err(|e| format!("Speech synthesis failed: {e}"))?;
        let Some((channels, sample_rate)) = format else {
            return Err("The voice produced no audio".into());
        };
        let frames = interleaved.len() / channels;
        let planar = (0..channels)
            .map(|c| (0..frames).map(|f| interleaved[f * channels + c]).collect())
            .collect();
        Ok((planar, sample_rate as u32))
    }
}

/// A voice offered by a synthesis backend.
#[derive(Debug, Clone)]
pub struct SynthVoice {
    /// Index for [`Speech::synthesize`].
    pub id: usize,
    pub name: String,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SynthInfo {
    pub voices: Vec<SynthVoice>,
    /// The backend's current rate and pitch (0..1), if it reports them.
    pub rate: Option<f32>,
    pub pitch: Option<f32>,
}

impl Default for Speech {
    fn default() -> Self {
        Self::new()
    }
}
