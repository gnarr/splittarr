//! Decodes the tracks a split wrote and checks them, and the outcome that reports them, against their source.

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use flac_codec::decode::{FlacSampleReader, Verified};
use flac_codec::metadata::Metadata;

use splittarr::domain::{SplitOutcome, SplitStatus};

use crate::common::audio::{Audio, AudioFormat};

#[derive(Debug, Clone)]
struct DecodedTrack {
    format: AudioFormat,
    total_samples: Option<u64>,
    md5_verified: bool,
    samples: Vec<i32>,
}

fn decode_flac(path: &Path) -> DecodedTrack {
    let mut reader = FlacSampleReader::open(path)
        .unwrap_or_else(|err| panic!("cannot open {}: {err}", path.display()));
    let format = AudioFormat {
        bits_per_sample: reader.bits_per_sample(),
        sample_rate: reader.sample_rate(),
        channels: u32::from(reader.channel_count()),
    };
    let total_samples = reader.total_samples();
    let mut samples = Vec::new();
    reader
        .read_to_end(&mut samples)
        .unwrap_or_else(|err| panic!("cannot decode {}: {err}", path.display()));
    let md5_verified = matches!(flac_codec::decode::verify(path), Ok(Verified::MD5Match));
    DecodedTrack {
        format,
        total_samples,
        md5_verified,
        samples,
    }
}

/// A track a split must write: its file name in the CUE's directory and the source frames it holds.
#[derive(Debug, Clone)]
pub(crate) struct ExpectedTrack<'audio> {
    pub(crate) file_name: String,
    source: &'audio Audio,
    frames: Range<u64>,
}

impl<'audio> ExpectedTrack<'audio> {
    pub(crate) fn new(file_name: &str, source: &'audio Audio, cd_frames: Range<u64>) -> Self {
        Self {
            file_name: file_name.to_owned(),
            source,
            frames: source.cd_frame_to_sample(cd_frames.start)
                ..source.cd_frame_to_sample(cd_frames.end),
        }
    }

    pub(crate) fn to_end(file_name: &str, source: &'audio Audio, start_cd_frame: u64) -> Self {
        Self {
            file_name: file_name.to_owned(),
            source,
            frames: source.cd_frame_to_sample(start_cd_frame)..source.frames(),
        }
    }
}

/// Checks every written track holds exactly its source range as FLAC.
pub(crate) fn assert_tracks(dir: &Path, tracks: &[PathBuf], expected: &[ExpectedTrack]) {
    let wanted: Vec<PathBuf> = expected
        .iter()
        .map(|track| dir.join(&track.file_name))
        .collect();
    assert_eq!(tracks, wanted, "the tracks the split reports");
    for (path, track) in wanted.iter().zip(expected) {
        let decoded = decode_flac(path);
        assert_eq!(
            decoded.format,
            track.source.format,
            "format of {}",
            path.display()
        );
        assert_eq!(
            decoded.total_samples,
            Some(track.frames.end - track.frames.start),
            "STREAMINFO total samples of {}",
            path.display()
        );
        assert!(
            decoded.md5_verified,
            "{} must decode to its own MD5",
            path.display()
        );
        assert!(
            decoded.samples == track.source.slice(track.frames.clone()),
            "{} must hold exactly frames {:?} of its source",
            path.display(),
            track.frames
        );
    }
}

pub(crate) fn assert_split(outcome: &SplitOutcome, dir: &Path, expected: &[ExpectedTrack]) {
    assert_eq!(
        (outcome.status, outcome.message.as_deref()),
        (SplitStatus::Split, None),
        "outcome {outcome:?}"
    );
    assert_tracks(dir, &outcome.tracks, expected);
}

/// File names in `dir`, sorted, so a test can state everything a split left behind.
pub(crate) fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("cannot list {}: {err}", dir.display()))
        .map(|entry| {
            entry
                .expect("a directory entry can be read")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}
