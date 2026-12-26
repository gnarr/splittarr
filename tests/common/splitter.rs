//! The splitter under test and the settings a test can vary; the only file that names the implementation.

use std::path::{Path, PathBuf};

use anyhow::Result;

use splittarr::adapters::filesystem_cue_input_inspector::FilesystemCueInputInspector;
use splittarr::adapters::filesystem_cue_reader::FilesystemCueReader;
use splittarr::adapters::symphonia_audio_files::SymphoniaAudioFiles;
use splittarr::application::ports::{CueParsing, CueSplitter};
use splittarr::application::split_cue_image::{ExistingTracks, SplitCueImage, SplitSettings};
use splittarr::bootstrap::settings::DEFAULT_LEGACY_ENCODING_LABELS;
use splittarr::domain::{Pregap, SplitOutcome};

pub(crate) const DEFAULT_TRACK_NAMING: &str = "%p - %a - %n - %t";

#[derive(Debug, Clone)]
pub(crate) struct SplitterSettings {
    pub(crate) parsing: CueParsing,
    pub(crate) existing_tracks: ExistingTracks,
    pub(crate) legacy_encodings: Vec<String>,
    pub(crate) naming: String,
    pub(crate) pregap: Pregap,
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
            pregap: Pregap::Discard,
        }
    }
}

pub(crate) async fn split(cue_path: &Path, settings: &SplitterSettings) -> Result<SplitOutcome> {
    split_with_inputs(cue_path, settings, &[], &[]).await
}

pub(crate) async fn split_with_inputs(
    cue_path: &Path,
    settings: &SplitterSettings,
    inputs: &[PathBuf],
    published: &[PathBuf],
) -> Result<SplitOutcome> {
    let cue_reader = FilesystemCueReader::new(&settings.legacy_encodings)?;
    let splitter = SplitCueImage::new(
        cue_reader.clone(),
        SymphoniaAudioFiles::new(),
        FilesystemCueInputInspector::new(cue_reader),
        SplitSettings {
            naming: settings.naming.parse()?,
            existing_tracks: settings.existing_tracks,
            parsing: settings.parsing,
            pregap: settings.pregap,
        },
    );
    splitter.split_cue(cue_path, inputs, published).await
}
