//! FastPlay's effects, ported from its C++ (C:\stuff\fastplay\src) to
//! FastEdit's planar, realtime-safe [`crate::Processor`] model.
//!
//! * `dsp`     — shared building blocks (reverb/dsp.h)
//! * `reverb`  — "Simple" reverb: 16-line feedback delay network (reverb/reverb.*)
//! * `efx`     — "Advanced" reverb: OpenAL EFX model with presets (reverb/efx_reverb.*)
//! * `basic`   — echo, EQ, compressor, normalizer, center cancel, stereo width
//!               (audio/basic_effects.h, effect_chain.cpp)

pub mod basic;
pub mod dsp;
pub mod efx;
pub mod reverb;
