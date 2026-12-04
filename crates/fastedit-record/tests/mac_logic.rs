//! The macOS backend's plain logic (`src/mac/logic.rs`: process grouping,
//! version checks, names, channel mapping, the resampler), tested on every
//! OS. The backend itself only builds on macOS, so the file is included
//! here directly.

#[allow(dead_code)]
#[path = "../src/mac/logic.rs"]
mod logic;
