//! The splitter under test and the settings a test can vary; the only file that names the implementation.

use std::path::{Path, PathBuf};

use anyhow::Result;

use splittarr::adapters::shnsplit_splitter::ShnsplitCueSplitter;
use splittarr::application::ports::CueSplitter;
use splittarr::cue_file::{CueReader, DEFAULT_LEGACY_ENCODING_LABELS};
use splittarr::domain::SplitOutcome;

pub(crate) const DEFAULT_TRACK_NAMING: &str = "%p - %a - %n - %t";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CueParsing {
    Strict,
    Lenient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExistingTracks {
    Overwrite,
    Keep,
}

#[derive(Debug, Clone)]
pub(crate) struct SplitterSettings {
    pub(crate) parsing: CueParsing,
    pub(crate) existing_tracks: ExistingTracks,
    pub(crate) legacy_encodings: Vec<String>,
    pub(crate) naming: String,
}

impl Default for SplitterSettings {
    fn default() -> Self {
        Self {
            parsing: CueParsing::Lenient,
            existing_tracks: ExistingTracks::Overwrite,
            legacy_encodings: DEFAULT_LEGACY_ENCODING_LABELS
                .iter()
                .map(|label| (*label).to_owned())
                .collect(),
            naming: DEFAULT_TRACK_NAMING.to_owned(),
        }
    }
}

pub(crate) async fn split(cue_path: &Path, settings: &SplitterSettings) -> Result<SplitOutcome> {
    let splitter = ShnsplitCueSplitter::new(
        CueReader::new(&settings.legacy_encodings)?,
        settings.parsing == CueParsing::Strict,
        PathBuf::from("shnsplit"),
        settings.existing_tracks == ExistingTracks::Overwrite,
        settings.naming.clone(),
    );
    splitter.split_cue(cue_path).await
}
