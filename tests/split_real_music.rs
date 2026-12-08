//! Splits real disc rips, downloaded once and cached, by the CUE sheets their rippers wrote, and checks the result against facts about each disc.

mod common;

use std::fs;
use std::io;
use std::io::Read;
use std::path::{Path, PathBuf};

use crc32fast::Hasher;
use flac_codec::byteorder::LittleEndian;
use flac_codec::decode::FlacByteReader;
use flac_codec::metadata::Metadata;
use tempfile::tempdir;
use thiserror::Error;

use splittarr::domain::SplitStatus;

use crate::common::download_cache::{DownloadError, Downloader, ValidationError};
use crate::common::splitter::{split, SplitterSettings};

const SAMPLES_PER_SECTOR: u64 = 588;

struct RemoteFile {
    name: &'static str,
    url: &'static str,
    sha1: &'static str,
}

struct Track {
    title: &'static str,
    first_sector: u64,
    last_sector: u64,
}

/// A disc rip as published: its audio image, the CUE sheet its ripper wrote, and facts about the disc.
struct Published {
    image: RemoteFile,
    cue: RemoteFile,
    performer: &'static str,
    album: &'static str,
    tracks: &'static [Track],
    pcm_crc32: u32,
}

#[derive(Debug, Error)]
enum PlaceError {
    #[error("cannot download the release: {0}")]
    Download(#[from] DownloadError),
    #[error("the release is not the one published: {0}")]
    Validation(#[from] ValidationError),
    #[error("cannot place the release: {0}")]
    Link(#[from] io::Error),
}

impl Published {
    /// Downloads the image and the CUE sheet, checks their SHA-1 and puts both into `dir`; returns the CUE sheet's path.
    async fn place(&self, downloader: &Downloader, dir: &Path) -> Result<PathBuf, PlaceError> {
        for file in [&self.image, &self.cue] {
            let cached = downloader.download(file.url, file.name).await?;
            Downloader::validate(&cached, file.sha1)?;
            let placed = dir.join(file.name);
            if fs::hard_link(&cached, &placed).is_err() {
                fs::copy(&cached, &placed)?;
            }
        }
        Ok(dir.join(self.cue.name))
    }
}

// CC BY-SA 4.0, https://archive.org/details/SixBillionHumansCantBeWrong_120, ripped with EAC 1.0 beta 3.
// The sectors are the TOC in the rip's EAC log; the CRC is the log's Copy CRC.
const SIX_BILLION_HUMANS: Published = Published {
    image: RemoteFile {
        name: "Chris Korda & The Church of Euthanasia - Six Billion Humans Can't Be Wrong.wav",
        url: "https://archive.org/download/SixBillionHumansCantBeWrong_120/ChrisKordaTheChurchOfEuthanasia-SixBillionHumansCantBeWrong.wav",
        sha1: "b3887e9c1afb358d1bdcd86789d3690e14cfdc90",
    },
    cue: RemoteFile {
        name: "ChrisKordaTheChurchOfEuthanasia-SixBillionHumansCantBeWrong.cue",
        url: "https://archive.org/download/SixBillionHumansCantBeWrong_120/ChrisKordaTheChurchOfEuthanasia-SixBillionHumansCantBeWrong.cue",
        sha1: "03fc365fe2ec99c8e0807fabdd69c8a0d174fcd9",
    },
    performer: "Chris Korda & The Church of Euthanasia",
    album: "Six Billion Humans Can't Be Wrong",
    tracks: &[
        Track {
            title: "Victim of Leisure",
            first_sector: 0,
            last_sector: 34_775,
        },
        Track {
            title: "Buy",
            first_sector: 34_776,
            last_sector: 53_367,
        },
        Track {
            title: "Buy More",
            first_sector: 53_368,
            last_sector: 70_038,
        },
        Track {
            title: "Six Billions Humans Can't Be Wrong",
            first_sector: 70_039,
            last_sector: 99_526,
        },
        Track {
            title: "Save The Planet, Kill Yourself",
            first_sector: 99_527,
            last_sector: 127_381,
        },
        Track {
            title: "Stencil",
            first_sector: 127_382,
            last_sector: 158_232,
        },
        Track {
            title: "Fleshdance",
            first_sector: 158_233,
            last_sector: 186_085,
        },
        Track {
            title: "Zeal",
            first_sector: 186_086,
            last_sector: 213_425,
        },
        Track {
            title: "Sex Is Good",
            first_sector: 213_426,
            last_sector: 237_518,
        },
        Track {
            title: "Sex Is Good (with Marilyn)",
            first_sector: 237_519,
            last_sector: 256_065,
        },
        Track {
            title: "Steel Peas",
            first_sector: 256_066,
            last_sector: 287_730,
        },
        Track {
            title: "I Just Can't Let Go",
            first_sector: 287_731,
            last_sector: 328_567,
        },
    ],
    pcm_crc32: 0xE025_CD1E,
};

#[tokio::test]
#[ignore = "downloads a 773 MB disc image; run with cargo test --release --test split_real_music -- --ignored"]
async fn six_billion_humans_cant_be_wrong_splits_at_the_tracks_of_its_toc() {
    let release = &SIX_BILLION_HUMANS;
    let disc = tempdir().expect("a temporary directory can be created");
    let cue = release
        .place(&Downloader::default(), disc.path())
        .await
        .unwrap_or_else(|err| panic!("{}: {err}", release.album));

    let outcome = split(&cue, &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(
        (outcome.status, outcome.message.as_deref()),
        (SplitStatus::Split, None),
        "outcome {outcome:?}"
    );
    let named: Vec<PathBuf> = release
        .tracks
        .iter()
        .enumerate()
        .map(|(position, track)| {
            disc.path().join(format!(
                "{} - {} - {:02} - {}.flac",
                release.performer,
                release.album,
                position + 1,
                track.title
            ))
        })
        .collect();
    assert_eq!(outcome.tracks, named, "the tracks the split reports");
    let mut crc = Hasher::new();
    for (path, track) in outcome.tracks.iter().zip(release.tracks) {
        let mut reader = FlacByteReader::open(path, LittleEndian)
            .unwrap_or_else(|err| panic!("cannot open {}: {err}", path.display()));
        assert_eq!(
            (
                reader.bits_per_sample(),
                reader.sample_rate(),
                reader.channel_count(),
                reader.total_samples(),
            ),
            (
                16,
                44_100,
                2,
                Some((track.last_sector - track.first_sector + 1) * SAMPLES_PER_SECTOR),
            ),
            "STREAMINFO of {}",
            path.display()
        );
        let mut pcm = Vec::new();
        reader
            .read_to_end(&mut pcm)
            .unwrap_or_else(|err| panic!("cannot decode {}: {err}", path.display()));
        crc.update(&pcm);
    }
    assert_eq!(
        format!("{:08X}", crc.finalize()),
        format!("{:08X}", release.pcm_crc32),
        "the tracks together must hold the image bit for bit"
    );
    Downloader::validate(&disc.path().join(release.image.name), release.image.sha1)
        .expect("the split leaves the image as it was");
}
