//! FastEdit core: sample storage, document model, undo, file I/O.
//! No UI or audio-device dependencies, so everything here is unit-testable.

pub mod audio;
pub mod channels;
pub mod document;
mod encode;
pub mod io;
pub mod loops;
mod opus;
pub mod progress;
mod resample;
pub mod storage;
pub mod time;

pub use audio::{Audio, AudioBuilder};
pub use channels::{ChannelMask, channel_name};
pub use loops::LoopPoints;
pub use document::{CrossfadeOptions, Document, Duck, FadeCurve, MixOptions, Selection};
pub use progress::{Cancelled, Progress};
