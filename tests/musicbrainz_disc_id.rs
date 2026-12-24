//! Computes the MusicBrainz disc TOC of generated images and states the lookup the diagnostic reports.

mod common;

use std::path::PathBuf;

use tempfile::tempdir;

use splittarr::adapters::filesystem_cue_reader::FilesystemCueReader;
use splittarr::adapters::musicbrainz_api::FilesystemMusicBrainzDiscReleaseLookup;
use splittarr::application::ports::{
    MusicBrainzDiscLookupRequest, MusicBrainzDiscLookupResult, MusicBrainzDiscReleaseLookup,
};
use splittarr::bootstrap::settings::{MusicBrainzSettings, DEFAULT_LEGACY_ENCODING_LABELS};

use crate::common::audio::{id3v2_tag, write_file, Audio, AudioFormat, WavHeader};
use crate::common::cue_sheet::{CueFile, CueSheet, CueTrack};

/// Nothing listens on the discard port, so the lookup fails after reporting the TOC it would send.
const UNREACHABLE_MUSICBRAINZ: &str = "http://127.0.0.1:9";

async fn diagnostic(cue_paths: Vec<PathBuf>) -> String {
    let lookup = FilesystemMusicBrainzDiscReleaseLookup::new(
        &MusicBrainzSettings {
            disc_lookup_enabled: true,
            base_url: UNREACHABLE_MUSICBRAINZ.to_owned(),
            trust_disc_lookup: false,
            add_missing_release_group_enabled: false,
        },
        FilesystemCueReader::new(DEFAULT_LEGACY_ENCODING_LABELS)
            .expect("the default labels are valid"),
    );
    match lookup
        .lookup_musicbrainz_disc_releases(MusicBrainzDiscLookupRequest { cue_paths })
        .await
        .expect("a lookup reports its outcome")
    {
        MusicBrainzDiscLookupResult::NotFound { diagnostic } => diagnostic,
        other => panic!("nothing answers at {UNREACHABLE_MUSICBRAINZ}, got {other:?}"),
    }
}

fn assert_lookup(diagnostic: &str, toc: &str, disc_id: &str) {
    for line in [
        format!("MusicBrainz TOC string: {toc}"),
        format!("MusicBrainz Disc ID: {disc_id}"),
        format!(
            "MusicBrainz request: path=/ws/2/discid/{disc_id} query=toc={toc}&inc=artists+recordings+release-groups&fmt=json"
        ),
    ] {
        assert!(
            diagnostic.lines().any(|reported| reported == line),
            "the diagnostic must report {line:?}:\n{diagnostic}"
        );
    }
}

fn assert_skipped(diagnostic: &str, reason: &str) {
    assert!(
        diagnostic
            .lines()
            .any(|line| line.starts_with("MusicBrainz lookup: skipped: ") && line.contains(reason)),
        "the lookup must be skipped because {reason:?}:\n{diagnostic}"
    );
}

fn three_tracks(file_name: &str) -> CueSheet {
    CueSheet::album(vec![CueFile::wave(
        file_name,
        vec![
            CueTrack::audio("One", 0),
            CueTrack::audio("Two", 167),
            CueTrack::audio("Three", 301),
        ],
    )])
}

#[tokio::test]
async fn a_cd_quality_flac_image_gives_its_toc_from_the_lead_in() {
    let dir = tempdir().expect("a temporary directory can be created");
    Audio::noise(AudioFormat::CD, 450, 1).write_flac(&dir.path().join("image.flac"));
    three_tracks("image.flac").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_lookup(
        &diagnostic,
        "1 3 600 150 317 451",
        "XlaXm0E_xuyD4TaEXBetS0dLjPM-",
    );
}

#[tokio::test]
async fn a_flac_image_with_an_id3v2_tag_in_front_is_measured_like_a_plain_one() {
    let dir = tempdir().expect("a temporary directory can be created");
    let image = dir.path().join("image.flac");
    Audio::noise(AudioFormat::CD, 450, 1).write_flac(&image);
    let flac = std::fs::read(&image).expect("the image is readable");
    write_file(&image, &[id3v2_tag(), flac].concat());
    three_tracks("image.flac").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_lookup(
        &diagnostic,
        "1 3 600 150 317 451",
        "XlaXm0E_xuyD4TaEXBetS0dLjPM-",
    );
}

#[tokio::test]
async fn a_cd_quality_wav_image_counts_whole_cd_frames_only() {
    let dir = tempdir().expect("a temporary directory can be created");
    let mut audio = Audio::noise(AudioFormat::CD, 450, 2);
    audio.samples.extend([0; 300 * 2]);
    audio.write_wav(&dir.path().join("image.wav"), WavHeader::Pcm);
    three_tracks("image.wav").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_lookup(
        &diagnostic,
        "1 3 600 150 317 451",
        "XlaXm0E_xuyD4TaEXBetS0dLjPM-",
    );
}

#[tokio::test]
async fn an_extensible_wav_image_is_measured_like_a_plain_one() {
    let dir = tempdir().expect("a temporary directory can be created");
    Audio::noise(AudioFormat::CD, 450, 3)
        .write_wav(&dir.path().join("image.wav"), WavHeader::Extensible);
    three_tracks("image.wav").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_lookup(
        &diagnostic,
        "1 3 600 150 317 451",
        "XlaXm0E_xuyD4TaEXBetS0dLjPM-",
    );
}

#[tokio::test]
async fn a_multi_file_image_offsets_each_file_by_the_ones_before_it() {
    let dir = tempdir().expect("a temporary directory can be created");
    Audio::noise(AudioFormat::CD, 300, 4).write_flac(&dir.path().join("b side.flac"));
    Audio::noise(AudioFormat::CD, 225, 5).write_wav(&dir.path().join("a side.wav"), WavHeader::Pcm);
    CueSheet::album(vec![
        CueFile::wave(
            "b side.flac",
            vec![CueTrack::audio("One", 0), CueTrack::audio("Two", 150)],
        ),
        CueFile::wave(
            "a side.wav",
            vec![CueTrack::audio("Three", 0), CueTrack::audio("Four", 100)],
        ),
    ])
    .write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_lookup(
        &diagnostic,
        "1 4 675 150 300 450 550",
        "plRZlAIxuB4ctq51KU3zG_WO02E-",
    );
}

#[tokio::test]
async fn an_image_named_by_a_file_line_per_track_is_measured_once() {
    let dir = tempdir().expect("a temporary directory can be created");
    Audio::noise(AudioFormat::CD, 450, 11).write_flac(&dir.path().join("image.flac"));
    CueSheet::album(vec![
        CueFile::wave("image.flac", vec![CueTrack::audio("One", 0)]),
        CueFile::wave("image.flac", vec![CueTrack::audio("Two", 167)]),
        CueFile::wave("image.flac", vec![CueTrack::audio("Three", 301)]),
    ])
    .write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_lookup(
        &diagnostic,
        "1 3 600 150 317 451",
        "XlaXm0E_xuyD4TaEXBetS0dLjPM-",
    );
}

#[tokio::test]
async fn the_cue_sheets_of_a_multi_disc_download_form_one_toc() {
    let dir = tempdir().expect("a temporary directory can be created");
    Audio::noise(AudioFormat::CD, 300, 6).write_flac(&dir.path().join("disc 1.flac"));
    Audio::noise(AudioFormat::CD, 300, 7).write_flac(&dir.path().join("disc 2.flac"));
    for disc in ["disc 1", "disc 2"] {
        CueSheet::album(vec![CueFile::wave(
            &format!("{disc}.flac"),
            vec![CueTrack::audio("One", 0), CueTrack::audio("Two", 150)],
        )])
        .write(&dir.path().join(format!("{disc}.cue")));
    }

    let diagnostic = diagnostic(vec![
        dir.path().join("disc 1.cue"),
        dir.path().join("disc 2.cue"),
    ])
    .await;

    assert_lookup(
        &diagnostic,
        "1 4 750 150 300 450 600",
        "6Vyz_n3sJHAnnFhNtqx4stFc.zE-",
    );
}

#[tokio::test]
async fn a_data_track_is_left_out_of_the_toc() {
    let dir = tempdir().expect("a temporary directory can be created");
    Audio::noise(AudioFormat::CD, 450, 8).write_flac(&dir.path().join("image.flac"));
    let mut sheet = three_tracks("image.flac");
    sheet.files[0].tracks.push(CueTrack::data(400));
    sheet.write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert!(
        diagnostic.contains("MusicBrainz TOC skipped non-audio track: number=04 format=MODE1/2352"),
        "{diagnostic}"
    );
    assert_lookup(
        &diagnostic,
        "1 3 600 150 317 451",
        "XlaXm0E_xuyD4TaEXBetS0dLjPM-",
    );
}

#[tokio::test]
async fn a_flac_image_above_44100_hz_skips_the_lookup() {
    let dir = tempdir().expect("a temporary directory can be created");
    let format = AudioFormat {
        bits_per_sample: 24,
        sample_rate: 96_000,
        channels: 2,
    };
    Audio::noise(format, 450, 9).write_flac(&dir.path().join("image.flac"));
    three_tracks("image.flac").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_skipped(&diagnostic, "unsupported sample rate 96000");
}

#[tokio::test]
async fn an_aiff_image_skips_the_lookup() {
    let dir = tempdir().expect("a temporary directory can be created");
    Audio::noise(AudioFormat::CD, 450, 10).write_aiff(&dir.path().join("image.aiff"));
    three_tracks("image.aiff").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_skipped(&diagnostic, "unsupported referenced audio extension .aiff");
}

#[tokio::test]
async fn a_wav_image_whose_header_claims_a_huge_chunk_skips_the_lookup() {
    let dir = tempdir().expect("a temporary directory can be created");
    let mut header = Vec::new();
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&36_u32.to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&u32::MAX.to_le_bytes());
    header.extend_from_slice(&1_u16.to_le_bytes());
    header.extend_from_slice(&2_u16.to_le_bytes());
    header.extend_from_slice(&44_100_u32.to_le_bytes());
    header.extend_from_slice(&(44_100_u32 * 4).to_le_bytes());
    header.extend_from_slice(&4_u16.to_le_bytes());
    header.extend_from_slice(&16_u16.to_le_bytes());
    write_file(&dir.path().join("image.wav"), &header);
    three_tracks("image.wav").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_skipped(&diagnostic, "WAV data chunk is missing");
}

#[tokio::test]
async fn a_missing_image_skips_the_lookup() {
    let dir = tempdir().expect("a temporary directory can be created");
    three_tracks("image.flac").write(&dir.path().join("image.cue"));

    let diagnostic = diagnostic(vec![dir.path().join("image.cue")]).await;

    assert_skipped(&diagnostic, "referenced audio file is missing");
}
