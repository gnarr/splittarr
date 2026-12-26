//! Helpers shared by the integration tests.
#![allow(
    dead_code,
    reason = "each test crate uses only part of the shared helpers"
)]

pub mod audio;
pub mod cue_sheet;
pub mod download_cache;
pub mod splitter;
pub mod tracks;
