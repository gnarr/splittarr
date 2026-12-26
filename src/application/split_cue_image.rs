//! Cuts the audio a CUE sheet references into tracks: read the sheet, measure each source, plan, extract.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::application::ports::{
    AudioFiles, CueInputInspector, CueParsing, CueSheetReader, CueSplitter, SourceCut,
};
use crate::domain::{plan_split, Pregap, SplitOutcome, SplitStatus, TrackNaming};

pub use crate::application::ports::ExistingTracks;

#[derive(Debug, Clone, serde::Serialize)]
pub struct SplitSettings {
    pub naming: TrackNaming,
    pub existing_tracks: ExistingTracks,
    pub parsing: CueParsing,
    pub pregap: Pregap,
}

pub struct SplitCueImage<R, A, I> {
    cue_reader: R,
    audio_files: A,
    inspector: I,
    settings: SplitSettings,
}

impl<R, A, I> SplitCueImage<R, A, I> {
    pub fn new(cue_reader: R, audio_files: A, inspector: I, settings: SplitSettings) -> Self {
        Self {
            cue_reader,
            audio_files,
            inspector,
            settings,
        }
    }
}

impl<R: CueSheetReader, A: AudioFiles, I: CueInputInspector> CueSplitter
    for SplitCueImage<R, A, I>
{
    fn settings_key(&self) -> Option<String> {
        serde_json::to_string(&self.settings).ok()
    }

    async fn split_cue(
        &self,
        cue_path: &Path,
        download_inputs: &[PathBuf],
        published: &[PathBuf],
    ) -> Result<SplitOutcome> {
        let cue = self
            .cue_reader
            .read_cue(cue_path, self.settings.parsing)
            .await?;
        let cue_dir = cue_path.parent().unwrap_or_else(|| Path::new("."));

        let sources: Vec<PathBuf> = cue
            .files
            .iter()
            .filter(|file| file.has_audio_tracks())
            .map(|file| cue_dir.join(&file.name))
            .collect();
        let mut missing = Vec::new();
        for source in &sources {
            if self.inspector.file_size(source).await?.is_none() {
                missing.push(source.display().to_string());
            }
        }
        if missing.len() == sources.len() {
            return Ok(skipped(
                "cue file does not reference an audio file in its directory".to_owned(),
            ));
        }
        if !missing.is_empty() {
            return Ok(failed(
                Vec::new(),
                format!(
                    "cue references audio that is missing: {}",
                    missing.join(", ")
                ),
            ));
        }

        let mut formats = Vec::with_capacity(sources.len());
        for source in &sources {
            match self.audio_files.audio_format(source).await {
                Ok(format) => formats.push(format),
                Err(err) => return Ok(failed(Vec::new(), format!("{err:#}"))),
            }
        }

        let plan = match plan_split(&cue, &formats, &self.settings.naming, self.settings.pregap) {
            Ok(plan) => plan,
            Err(err) => return Ok(failed(Vec::new(), err.to_string())),
        };
        let targets: Vec<PathBuf> = plan
            .files
            .iter()
            .flat_map(|file| &file.tracks)
            .map(|track| cue_dir.join(&track.file_name))
            .collect();

        for target in &targets {
            for source in sources.iter().chain(download_inputs) {
                if target == source || self.inspector.is_same_file(target, source).await? {
                    return Ok(failed(
                        Vec::new(),
                        format!(
                            "track {} would be written over audio referenced by a cue",
                            target.display()
                        ),
                    ));
                }
            }
        }

        if self.settings.existing_tracks == ExistingTracks::Keep {
            let mut existing = Vec::new();
            for target in &targets {
                if !published.contains(target) && self.inspector.file_size(target).await?.is_some()
                {
                    existing.push(target.display().to_string());
                }
            }
            if !existing.is_empty() {
                return Ok(SplitOutcome {
                    pregap: None,
                    status: SplitStatus::TracksExist,
                    tracks: Vec::new(),
                    message: Some(format!(
                        "track file(s) already exist and overwriting is off: {}",
                        existing.join(", ")
                    )),
                });
            }
        }

        let cuts: Vec<SourceCut> = plan
            .files
            .into_iter()
            .map(|file| SourceCut {
                source: cue_dir.join(&file.source_name),
                track_encoding: file.track_encoding,
                tracks: file
                    .tracks
                    .into_iter()
                    .filter(|track| !published.contains(&cue_dir.join(&track.file_name)))
                    .collect(),
            })
            .filter(|cut| !cut.tracks.is_empty())
            .collect();
        let extraction = self
            .audio_files
            .extract_tracks(&cuts, cue_dir, self.settings.existing_tracks)
            .await;
        let pregap = plan.has_pregap.then(|| targets[0].clone());
        Ok(match extraction.error {
            Some(error) => SplitOutcome {
                pregap: pregap.filter(|path| extraction.written.contains(path)),
                ..failed(extraction.written, error)
            },
            None => SplitOutcome {
                pregap,
                status: SplitStatus::Split,
                tracks: targets,
                message: None,
            },
        })
    }
}

fn skipped(message: String) -> SplitOutcome {
    SplitOutcome {
        pregap: None,
        status: SplitStatus::Skipped,
        tracks: Vec::new(),
        message: Some(message),
    }
}

fn failed(tracks: Vec<PathBuf>, message: String) -> SplitOutcome {
    SplitOutcome {
        pregap: None,
        status: SplitStatus::Failed,
        tracks,
        message: Some(message),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::{Path, PathBuf};

    use anyhow::{anyhow, Result};
    use tempfile::{tempdir, TempDir};

    use super::{ExistingTracks, SplitCueImage, SplitSettings};
    use crate::adapters::filesystem_cue_input_inspector::FilesystemCueInputInspector;
    use crate::adapters::filesystem_cue_reader::FilesystemCueReader;
    use crate::application::ports::{
        AudioFiles, CueParsing, CueSheetReader, CueSplitter, SourceCut, TrackExtraction,
    };
    use crate::domain::{
        AudioEncoding, AudioFormat, CdFrames, ParsedCue, ParsedCueFile, ParsedCueTrack, Pregap,
        SplitOutcome, SplitStatus,
    };

    struct FakeCueReader {
        cue: ParsedCue,
    }

    impl CueSheetReader for FakeCueReader {
        async fn read_cue(&self, _cue_path: &Path, _parsing: CueParsing) -> Result<ParsedCue> {
            Ok(self.cue.clone())
        }
    }

    #[derive(Default)]
    struct FakeAudioFiles {
        unreadable: bool,
        failure: Option<(usize, String)>,
        extractions: RefCell<Vec<SourceCut>>,
    }

    impl AudioFiles for FakeAudioFiles {
        async fn audio_format(&self, path: &Path) -> Result<AudioFormat> {
            if self.unreadable {
                return Err(anyhow!("unsupported audio format of {}", path.display()));
            }
            Ok(AudioFormat {
                encoding: AudioEncoding::Flac,
                sample_rate: 44_100,
                channels: 2,
                bits_per_sample: 16,
                total_samples: 44_100 * 600,
            })
        }

        async fn extract_tracks(
            &self,
            cuts: &[SourceCut],
            output_dir: &Path,
            _existing_tracks: ExistingTracks,
        ) -> TrackExtraction {
            self.extractions.borrow_mut().extend(cuts.iter().cloned());
            let planned: Vec<PathBuf> = cuts
                .iter()
                .flat_map(|cut| &cut.tracks)
                .map(|track| output_dir.join(&track.file_name))
                .collect();
            match &self.failure {
                Some((written, error)) => TrackExtraction {
                    written: planned[..*written].to_vec(),
                    error: Some(error.clone()),
                },
                None => TrackExtraction {
                    written: planned,
                    error: None,
                },
            }
        }
    }

    fn cue(tracks: &[(&str, &str, u64)]) -> ParsedCue {
        ParsedCue {
            title: Some("Album".into()),
            performer: Some("Artist".into()),
            files: vec![ParsedCueFile {
                name: "album.flac".into(),
                tracks: tracks
                    .iter()
                    .map(|(number, title, seconds)| ParsedCueTrack {
                        number: (*number).into(),
                        title: Some((*title).into()),
                        performer: None,
                        is_audio: true,
                        index_01: Some(CdFrames(seconds * 75)),
                    })
                    .collect(),
            }],
        }
    }

    fn two_tracks() -> ParsedCue {
        cue(&[("01", "One", 0), ("02", "Two", 10)])
    }

    fn album(files: &[&str]) -> TempDir {
        let dir = tempdir().expect("a temporary directory can be created");
        for name in files {
            fs::write(dir.path().join(name), b"existing").expect("a file can be written");
        }
        dir
    }

    async fn split(
        dir: &Path,
        cue: ParsedCue,
        audio_files: &FakeAudioFiles,
        existing_tracks: ExistingTracks,
    ) -> SplitOutcome {
        SplitCueImage::new(
            FakeCueReader { cue },
            audio_files,
            FilesystemCueInputInspector::new(FilesystemCueReader::default()),
            SplitSettings {
                naming: "%n - %t".parse().expect("the format is valid"),
                existing_tracks,
                parsing: CueParsing::Lenient,
                pregap: Pregap::Discard,
            },
        )
        .split_cue(&dir.join("album.cue"), &[], &[])
        .await
        .expect("the split runs")
    }

    impl AudioFiles for &FakeAudioFiles {
        async fn audio_format(&self, path: &Path) -> Result<AudioFormat> {
            (*self).audio_format(path).await
        }

        async fn extract_tracks(
            &self,
            cuts: &[SourceCut],
            output_dir: &Path,
            existing_tracks: ExistingTracks,
        ) -> TrackExtraction {
            (*self)
                .extract_tracks(cuts, output_dir, existing_tracks)
                .await
        }
    }

    #[tokio::test]
    async fn splits_into_the_cue_directory_and_reports_every_track() {
        let dir = album(&["album.flac"]);
        let audio_files = FakeAudioFiles::default();

        let outcome = split(dir.path(), two_tracks(), &audio_files, ExistingTracks::Keep).await;

        assert_eq!(
            outcome,
            SplitOutcome {
                pregap: None,
                status: SplitStatus::Split,
                tracks: vec![
                    dir.path().join("01 - One.flac"),
                    dir.path().join("02 - Two.flac")
                ],
                message: None,
            }
        );
        let extractions = audio_files.extractions.borrow();
        assert_eq!(extractions[0].source, dir.path().join("album.flac"));
        assert_eq!(extractions[0].track_encoding, AudioEncoding::Flac);
    }

    #[tokio::test]
    async fn skips_a_cue_whose_audio_is_not_in_its_directory() {
        let dir = album(&[]);
        let audio_files = FakeAudioFiles::default();

        let outcome = split(
            dir.path(),
            two_tracks(),
            &audio_files,
            ExistingTracks::Overwrite,
        )
        .await;

        assert_eq!(outcome.status, SplitStatus::Skipped);
        assert_eq!(
            outcome.message.as_deref(),
            Some("cue file does not reference an audio file in its directory")
        );
        assert!(audio_files.extractions.borrow().is_empty());
    }

    #[tokio::test]
    async fn keeping_existing_tracks_skips_the_split_when_one_exists() {
        let dir = album(&["album.flac", "02 - Two.flac"]);
        let audio_files = FakeAudioFiles::default();

        let outcome = split(dir.path(), two_tracks(), &audio_files, ExistingTracks::Keep).await;

        assert_eq!(outcome.status, SplitStatus::TracksExist, "{outcome:?}");
        assert!(outcome.tracks.is_empty());
        assert!(audio_files.extractions.borrow().is_empty());
    }

    #[tokio::test]
    async fn overwriting_splits_over_existing_tracks() {
        let dir = album(&["album.flac", "02 - Two.flac"]);
        let audio_files = FakeAudioFiles::default();

        let outcome = split(
            dir.path(),
            two_tracks(),
            &audio_files,
            ExistingTracks::Overwrite,
        )
        .await;

        assert_eq!(outcome.status, SplitStatus::Split, "{outcome:?}");
    }

    #[tokio::test]
    async fn unreadable_audio_fails_before_anything_is_cut() {
        let dir = album(&["album.flac"]);
        let audio_files = FakeAudioFiles {
            unreadable: true,
            ..FakeAudioFiles::default()
        };

        let outcome = split(
            dir.path(),
            two_tracks(),
            &audio_files,
            ExistingTracks::Overwrite,
        )
        .await;

        assert_eq!(outcome.status, SplitStatus::Failed);
        assert!(outcome.tracks.is_empty());
        assert!(audio_files.extractions.borrow().is_empty());
    }

    #[tokio::test]
    async fn a_failed_extraction_reports_the_tracks_it_wrote() {
        let dir = album(&["album.flac"]);
        let audio_files = FakeAudioFiles {
            failure: Some((1, "disk is full".into())),
            ..FakeAudioFiles::default()
        };

        let outcome = split(
            dir.path(),
            two_tracks(),
            &audio_files,
            ExistingTracks::Overwrite,
        )
        .await;

        assert_eq!(
            outcome,
            SplitOutcome {
                pregap: None,
                status: SplitStatus::Failed,
                tracks: vec![dir.path().join("01 - One.flac")],
                message: Some("disk is full".into()),
            }
        );
    }

    #[tokio::test]
    async fn refuses_a_track_named_like_the_audio_it_is_cut_from() {
        let dir = album(&["album.flac"]);
        let audio_files = FakeAudioFiles::default();
        let mut cue = two_tracks();
        cue.files[0].name = "01 - One.flac".into();
        fs::write(dir.path().join("01 - One.flac"), b"source").expect("a file can be written");

        let outcome = split(dir.path(), cue, &audio_files, ExistingTracks::Overwrite).await;

        assert_eq!(outcome.status, SplitStatus::Failed);
        assert!(
            outcome
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("would be written over audio referenced by a cue"),
            "{outcome:?}"
        );
        assert!(audio_files.extractions.borrow().is_empty());
    }
}
