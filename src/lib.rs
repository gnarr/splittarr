//! Splittarr's library: the domain, the application use cases, their adapters and the bootstrap settings.
#![expect(
    async_fn_in_trait,
    reason = "the ports run on a LocalSet; the library's only consumers are the binary and its tests"
)]

pub mod adapters;
pub mod application;
pub mod bootstrap;
pub mod cue_file;
pub mod domain;
