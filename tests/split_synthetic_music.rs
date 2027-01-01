//! Splits generated audio through the configured CUE splitter and states what each kind of input produces.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::{tempdir, TempDir};

use splittarr::application::ports::CueParsing;
use splittarr::application::split_cue_image::ExistingTracks;
use splittarr::domain::{Pregap, SplitStatus};

use crate::common::audio::{
    apev2_tag, apev2_tag_without_header, id3v1_tag, id3v2_tag, id3v2_tag_with_footer,
    with_non_cd_cuesheet, without_stream_info, write_file, Audio, AudioFormat, WavHeader,
};
use crate::common::cue_sheet::{CueFile, CueSheet, CueTrack};
use crate::common::splitter::{split, SplitterSettings};
use crate::common::tracks::{assert_split, entries, ExpectedTrack};

/// 6 s of audio cut at a frame that is not a whole second, so a rounded cut cannot pass.
const LENGTH: u64 = 450;
const SECOND_START: u64 = 167;
const THIRD_START: u64 = 301;

fn three_tracks(file_name: &str) -> CueSheet {
    CueSheet::album(vec![CueFile::wave(
        file_name,
        vec![
            CueTrack::audio("One", 0),
            CueTrack::audio("Two", SECOND_START),
            CueTrack::audio("Three", THIRD_START),
        ],
    )])
}

fn three_expected_tracks(audio: &Audio) -> Vec<ExpectedTrack<'_>> {
    vec![
        ExpectedTrack::new("Artist - Album - 01 - One.flac", audio, 0..SECOND_START),
        ExpectedTrack::new(
            "Artist - Album - 02 - Two.flac",
            audio,
            SECOND_START..THIRD_START,
        ),
        ExpectedTrack::to_end("Artist - Album - 03 - Three.flac", audio, THIRD_START),
    ]
}

struct Album {
    dir: TempDir,
}

impl Album {
    fn new() -> Self {
        Self {
            dir: tempdir().expect("a temporary directory can be created"),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn dir(&self) -> &Path {
        self.dir.path()
    }
}

async fn split_flac(format: AudioFormat) {
    let album = Album::new();
    let audio = Audio::noise(format, LENGTH, 1);
    audio.write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn splits_16_bit_44100_flac_at_every_index_01() {
    split_flac(AudioFormat::CD).await;
}

#[tokio::test]
async fn splits_six_channel_flac() {
    split_flac(AudioFormat {
        channels: 6,
        ..AudioFormat::CD
    })
    .await;
}

#[tokio::test]
async fn splits_24_bit_48000_flac_at_every_index_01() {
    split_flac(AudioFormat {
        bits_per_sample: 24,
        sample_rate: 48_000,
        channels: 2,
    })
    .await;
}

#[tokio::test]
async fn splits_24_bit_96000_flac_at_every_index_01() {
    split_flac(AudioFormat {
        bits_per_sample: 24,
        sample_rate: 96_000,
        channels: 2,
    })
    .await;
}

#[tokio::test]
async fn splits_24_bit_192000_flac_at_every_index_01() {
    split_flac(AudioFormat {
        bits_per_sample: 24,
        sample_rate: 192_000,
        channels: 2,
    })
    .await;
}

#[tokio::test]
async fn splits_pcm_wav_into_flac() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 12);
    audio.write_wav(&album.path("image.wav"), WavHeader::Pcm);
    three_tracks("image.wav").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn splits_six_channel_pcm_wav_into_flac() {
    let album = Album::new();
    let audio = Audio::noise(
        AudioFormat {
            channels: 6,
            ..AudioFormat::CD
        },
        LENGTH,
        13,
    );
    audio.write_wav(&album.path("image.wav"), WavHeader::Pcm);
    three_tracks("image.wav").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn a_truncated_flac_fails_the_split_naming_the_source() {
    let album = Album::new();
    let image = album.path("image.flac");
    Audio::noise(AudioFormat::CD, LENGTH, 14).write_flac(&image);
    let whole = fs::read(&image).expect("the image is readable");
    fs::write(&image, &whole[..whole.len() * 2 / 3]).expect("the image can be truncated");
    three_tracks("image.flac").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    let message = outcome.message.as_deref().unwrap_or_default();
    assert!(
        message.starts_with(&format!("failed to cut {}", image.display())),
        "{message}"
    );
    assert_eq!(
        outcome.tracks,
        [
            album.path(".splittarr-1.partial"),
            album.path(".splittarr-2.partial"),
        ],
        "the finished and the half-written track are both reported"
    );
    assert_eq!(
        entries(album.dir()),
        [
            ".splittarr-1.partial",
            ".splittarr-2.partial",
            "image.cue",
            "image.flac",
        ]
    );
}

#[tokio::test]
async fn a_track_that_cannot_take_its_name_fails_the_split_reporting_every_file() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 39).write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    fs::create_dir(album.path("Artist - Album - 02 - Two.flac"))
        .expect("a directory can take the track's name");

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    assert_eq!(
        outcome.tracks,
        [
            album.path("Artist - Album - 01 - One.flac"),
            album.path(".splittarr-2.partial"),
            album.path(".splittarr-3.partial"),
        ]
    );
    assert_eq!(
        entries(album.dir()),
        [
            ".splittarr-2.partial",
            ".splittarr-3.partial",
            "Artist - Album - 01 - One.flac",
            "Artist - Album - 02 - Two.flac",
            "image.cue",
            "image.flac",
        ]
    );
}

#[tokio::test]
async fn writes_a_track_whose_name_is_as_long_as_a_file_name_can_be() {
    const LONGEST_FILE_NAME: usize = 255;
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 40);
    audio.write_flac(&album.path("image.flac"));
    let title = "a".repeat(LONGEST_FILE_NAME - ".flac".len());
    CueSheet::album(vec![CueFile::wave(
        "image.flac",
        vec![CueTrack::audio(&title, 0)],
    )])
    .write(&album.path("image.cue"));

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            naming: "%t".to_owned(),
            ..SplitterSettings::default()
        },
    )
    .await
    .expect("the split runs");

    assert_split(
        &outcome,
        album.dir(),
        &[ExpectedTrack::to_end(&format!("{title}.flac"), &audio, 0)],
    );
}

#[tokio::test]
async fn a_flac_with_a_damaged_frame_fails_the_split_instead_of_shifting_the_cuts() {
    let album = Album::new();
    let image = album.path("image.flac");
    Audio::noise(AudioFormat::CD, LENGTH, 30).write_flac(&image);
    let mut bytes = fs::read(&image).expect("the image is readable");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    write_file(&image, &bytes);
    three_tracks("image.flac").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    let message = outcome.message.as_deref().unwrap_or_default();
    assert!(message.contains("audio ended at sample"), "{message}");
}

async fn split_flac_rewritten_by(rewrite: impl FnOnce(Vec<u8>) -> Vec<u8>) {
    let album = Album::new();
    let image = album.path("image.flac");
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 31);
    audio.write_flac(&image);
    let plain = fs::read(&image).expect("the image is readable");
    write_file(&image, &rewrite(plain));
    three_tracks("image.flac").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn splits_a_flac_with_an_id3v2_tag_in_front() {
    split_flac_rewritten_by(|flac| [id3v2_tag(), flac].concat()).await;
}

#[tokio::test]
async fn splits_a_flac_with_an_id3v2_tag_that_has_a_footer_in_front() {
    split_flac_rewritten_by(|flac| [id3v2_tag_with_footer(), flac].concat()).await;
}

#[tokio::test]
async fn splits_a_flac_with_an_apev2_tag_without_a_header_at_the_end() {
    split_flac_rewritten_by(|flac| [flac, apev2_tag_without_header()].concat()).await;
}

#[tokio::test]
async fn a_flac_without_stream_info_fails_the_split() {
    let album = Album::new();
    let image = album.path("image.flac");
    Audio::noise(AudioFormat::CD, LENGTH, 41).write_flac(&image);
    let flac = fs::read(&image).expect("the image is readable");
    write_file(&image, &without_stream_info(flac));
    three_tracks("image.flac").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    let message = outcome.message.as_deref().unwrap_or_default();
    assert!(message.contains("no STREAMINFO block"), "{message}");
    assert_eq!(entries(album.dir()), ["image.cue", "image.flac"]);
}

#[tokio::test]
async fn preserves_an_id3_signature_inside_the_last_flac_frame() {
    let album = Album::new();
    let image = album.path("image.flac");
    let mut audio = Audio::noise(
        AudioFormat {
            channels: 1,
            ..AudioFormat::CD
        },
        LENGTH,
        31,
    );
    // A verbatim mono frame ends with big-endian samples and a two-byte CRC.
    let start = audio.samples.len() - 63;
    audio.samples[start..start + 2].copy_from_slice(&[0x5441, 0x4700]);
    audio.write_flac(&image);
    let bytes = fs::read(&image).unwrap();
    assert!(bytes[bytes.len() - 128..].starts_with(b"TAG"));
    three_tracks("image.flac").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .unwrap();
    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn splits_a_flac_with_an_id3v1_tag_at_the_end() {
    split_flac_rewritten_by(|flac| [flac, id3v1_tag()].concat()).await;
}

#[tokio::test]
async fn splits_a_flac_with_an_apev2_and_an_id3v1_tag_at_the_end() {
    split_flac_rewritten_by(|flac| [flac, apev2_tag(), id3v1_tag()].concat()).await;
}

#[tokio::test]
async fn splits_a_flac_whose_embedded_cuesheet_is_not_cd_compliant() {
    split_flac_rewritten_by(|flac| with_non_cd_cuesheet(&flac)).await;
}

#[tokio::test]
async fn splits_16_bit_mono_flac() {
    split_flac(AudioFormat {
        channels: 1,
        ..AudioFormat::CD
    })
    .await;
}

#[tokio::test]
async fn splits_32_bit_flac() {
    split_flac(AudioFormat {
        bits_per_sample: 32,
        ..AudioFormat::CD
    })
    .await;
}

#[tokio::test]
async fn an_index_00_gap_stays_at_the_end_of_the_previous_track() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 8);
    audio.write_flac(&album.path("image.flac"));
    CueSheet::album(vec![CueFile::wave(
        "image.flac",
        vec![
            CueTrack::audio("One", 0),
            CueTrack::audio("Two", SECOND_START).with_pregap_from(SECOND_START - 40),
            CueTrack::audio("Three", THIRD_START).with_pregap_from(THIRD_START - 75),
        ],
    )])
    .write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn skips_a_cue_whose_audio_is_missing() {
    let album = Album::new();
    three_tracks("image.flac").write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Skipped, "outcome {outcome:?}");
    assert_eq!(
        outcome.message.as_deref(),
        Some("cue file does not reference an audio file in its directory")
    );
    assert!(outcome.tracks.is_empty(), "outcome {outcome:?}");
    assert_eq!(entries(album.dir()), ["image.cue"]);
}

#[tokio::test]
async fn skips_a_cue_that_names_no_audio_track() {
    let data_only = CueSheet::album(vec![CueFile::binary("data.bin", vec![CueTrack::data(0)])]);
    let sheets = [
        ("a remark", "REM just a note\n".to_owned()),
        ("not a cue", "not a cue\n".to_owned()),
        (
            "a FILE without tracks",
            "FILE \"data.bin\" BINARY\n".to_owned(),
        ),
        ("only data tracks", data_only.text()),
    ];
    for (sheet, text) in sheets {
        for image_present in [false, true] {
            let album = Album::new();
            write_file(&album.path("image.cue"), text.as_bytes());
            if image_present {
                write_file(&album.path("data.bin"), b"data");
            }

            let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
                .await
                .expect("the split runs");

            assert_eq!(
                (outcome.status, outcome.tracks.len()),
                (SplitStatus::Skipped, 0),
                "{sheet}, image present: {image_present}, outcome {outcome:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_cue_with_only_some_of_its_audio_missing_fails_naming_the_missing_file() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 32).write_flac(&album.path("first.flac"));
    CueSheet::album(vec![
        CueFile::wave("first.flac", vec![CueTrack::audio("One", 0)]),
        CueFile::wave("second.flac", vec![CueTrack::audio("Two", 0)]),
    ])
    .write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    assert_eq!(
        outcome.message,
        Some(format!(
            "cue references audio that is missing: {}",
            album.path("second.flac").display()
        ))
    );
    assert!(outcome.tracks.is_empty(), "outcome {outcome:?}");
    assert_eq!(entries(album.dir()), ["first.flac", "image.cue"]);
}

#[tokio::test]
async fn a_file_holding_only_data_is_left_alone_beside_the_audio() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 33);
    write_file(&album.path("data.bin"), b"data");
    audio.write_flac(&album.path("audio.flac"));
    CueSheet::album(vec![
        CueFile::binary("data.bin", vec![CueTrack::data(0)]),
        CueFile::wave("audio.flac", vec![CueTrack::audio("Two", 0)]),
    ])
    .write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(
        &outcome,
        album.dir(),
        &[ExpectedTrack::to_end(
            "Artist - Album - 02 - Two.flac",
            &audio,
            0,
        )],
    );
}

#[tokio::test]
async fn a_cue_that_repeats_the_file_line_for_every_track_is_cut_like_one_image() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 34);
    audio.write_flac(&album.path("image.flac"));
    CueSheet::album(vec![
        CueFile::wave("image.flac", vec![CueTrack::audio("One", 0)]),
        CueFile::wave("image.flac", vec![CueTrack::audio("Two", SECOND_START)]),
        CueFile::wave("image.flac", vec![CueTrack::audio("Three", THIRD_START)]),
    ])
    .write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

async fn split_legacy_cue(label: &str, settings: &SplitterSettings, titles: [&str; 3]) {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 17);
    let image = format!("{}.flac", titles[0]);
    audio.write_flac(&album.path(&image));
    let mut sheet = CueSheet::album(vec![CueFile::wave(
        &image,
        vec![
            CueTrack::audio(titles[0], 0),
            CueTrack::audio(titles[1], SECOND_START),
            CueTrack::audio(titles[2], THIRD_START),
        ],
    )]);
    sheet.performer = Some(titles[1].to_owned());
    sheet.write_encoded(&album.path("image.cue"), label);

    let outcome = split(&album.path("image.cue"), settings)
        .await
        .expect("the split runs");

    let performer = titles[1];
    assert_split(
        &outcome,
        album.dir(),
        &[
            ExpectedTrack::new(
                &format!("{performer} - Album - 01 - {}.flac", titles[0]),
                &audio,
                0..SECOND_START,
            ),
            ExpectedTrack::new(
                &format!("{performer} - Album - 02 - {}.flac", titles[1]),
                &audio,
                SECOND_START..THIRD_START,
            ),
            ExpectedTrack::to_end(
                &format!("{performer} - Album - 03 - {}.flac", titles[2]),
                &audio,
                THIRD_START,
            ),
        ],
    );
}

#[tokio::test]
async fn splits_a_windows_1251_cue_with_cyrillic_names() {
    split_legacy_cue(
        "windows-1251",
        &SplitterSettings::default(),
        ["Образ", "Виконавець", "Частина третя"],
    )
    .await;
}

#[tokio::test]
async fn splits_a_windows_1250_cue_with_central_european_names() {
    split_legacy_cue(
        "windows-1250",
        &SplitterSettings::default(),
        ["Łąka", "Žluťoučký kůň", "Ősz"],
    )
    .await;
}

#[tokio::test]
async fn splits_a_cue_in_a_configured_encoding_outside_the_defaults() {
    split_legacy_cue(
        "windows-1252",
        &SplitterSettings {
            legacy_encodings: vec!["windows-1252".to_owned()],
            ..SplitterSettings::default()
        },
        ["Café", "Señor", "Über"],
    )
    .await;
}

#[tokio::test]
async fn a_legacy_cue_no_configured_encoding_resolves_is_an_error() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 18).write_flac(&album.path("Señor.flac"));
    three_tracks("Señor.flac").write_encoded(&album.path("image.cue"), "windows-1252");

    let error = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect_err("no default encoding decodes the FILE name to a file that exists");

    let message = format!("{error:#}");
    assert!(
        message.contains("no candidate decoding resolved all FILE references"),
        "{message}"
    );
    assert_eq!(entries(album.dir()), ["Señor.flac", "image.cue"]);
}

fn with_unknown_line(file_name: &str) -> CueSheet {
    let mut sheet = three_tracks(file_name);
    sheet.extra_lines.push("FLAGS DCP".to_owned());
    sheet
}

#[tokio::test]
async fn strict_parsing_rejects_a_cue_with_an_unknown_line() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 19).write_flac(&album.path("image.flac"));
    with_unknown_line("image.flac").write(&album.path("image.cue"));

    let error = split(
        &album.path("image.cue"),
        &SplitterSettings {
            parsing: CueParsing::Strict,
            ..SplitterSettings::default()
        },
    )
    .await
    .expect_err("strict parsing refuses the line");

    let message = format!("{error:#}");
    assert!(message.contains("strict mode failure"), "{message}");
    assert_eq!(entries(album.dir()), ["image.cue", "image.flac"]);
}

#[tokio::test]
async fn a_utf8_cue_with_a_byte_order_mark() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 21);
    audio.write_flac(&album.path("image.flac"));
    let sheet = CueSheet::album(vec![CueFile::wave(
        "image.flac",
        vec![
            CueTrack::audio("One", 0),
            CueTrack::audio("Two", SECOND_START),
            CueTrack::audio("Three", THIRD_START),
        ],
    )]);
    let mut text = sheet.text();
    text.insert(0, '\u{feff}');
    write_file(&album.path("image.cue"), text.as_bytes());

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn overwrite_replaces_the_tracks_of_an_earlier_split() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 22);
    audio.write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    let settings = SplitterSettings::default();
    split(&album.path("image.cue"), &settings)
        .await
        .expect("the first split runs");
    fs::write(album.path("Artist - Album - 02 - Two.flac"), b"stale")
        .expect("a track can be replaced");

    let outcome = split(&album.path("image.cue"), &settings)
        .await
        .expect("the second split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
}

#[tokio::test]
async fn overwrite_leaves_nothing_of_a_longer_file_at_a_track_name() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 23);
    audio.write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    let settings = SplitterSettings::default();
    split(&album.path("image.cue"), &settings)
        .await
        .expect("the first split runs");
    let track = album.path("Artist - Album - 02 - Two.flac");
    let clean = fs::read(&track).expect("the track is readable");
    fs::write(&track, vec![0xAA; clean.len() * 2]).expect("a longer file can be written");

    let outcome = split(&album.path("image.cue"), &settings)
        .await
        .expect("the second split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
    assert_eq!(fs::read(&track).expect("the track is readable"), clean);
}

#[cfg(unix)]
#[tokio::test]
async fn keep_preserves_a_dangling_symlink_missed_by_preflight() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 24).write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    let occupied = album.path("Artist - Album - 02 - Two.flac");
    let missing = album.path("missing.flac");
    std::os::unix::fs::symlink(&missing, &occupied).unwrap();

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            existing_tracks: ExistingTracks::Keep,
            ..SplitterSettings::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(outcome.status, SplitStatus::Failed);
    assert_eq!(fs::read_link(&occupied).unwrap(), missing);
    assert_eq!(
        outcome.tracks,
        [
            album.path("Artist - Album - 01 - One.flac"),
            album.path(".splittarr-2.partial"),
            album.path(".splittarr-3.partial"),
        ]
    );
    assert!(outcome.tracks.iter().all(|path| path.is_file()));
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_at_a_track_name_is_replaced_and_its_target_left_alone() {
    let album = Album::new();
    let elsewhere = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 24);
    audio.write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    let target = elsewhere.path("kept.flac");
    fs::write(&target, b"kept").expect("the symlink target can be written");
    let track = album.path("Artist - Album - 02 - Two.flac");
    std::os::unix::fs::symlink(&target, &track).expect("a symlink can be created");

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
    assert_eq!(fs::read(&target).expect("the target is readable"), b"kept");
    assert!(fs::symlink_metadata(&track)
        .expect("the track exists")
        .file_type()
        .is_file());
}

#[tokio::test]
async fn refuses_a_track_name_that_is_another_name_of_the_source() {
    let album = Album::new();
    let image = album.path("image.flac");
    Audio::noise(AudioFormat::CD, LENGTH, 26).write_flac(&image);
    three_tracks("image.flac").write(&album.path("image.cue"));
    let track = album.path("Artist - Album - 02 - Two.flac");
    fs::hard_link(&image, &track).expect("a hard link can be created");
    let before = fs::read(&image).expect("the source is readable");

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    assert_eq!(
        outcome.message,
        Some(format!(
            "track {} would be written over audio referenced by a cue",
            track.display()
        ))
    );
    assert!(outcome.tracks.is_empty(), "outcome {outcome:?}");
    assert_eq!(fs::read(&image).expect("the source is readable"), before);
}

#[tokio::test]
async fn refuses_a_track_named_like_the_second_audio_file_of_the_cue() {
    let album = Album::new();
    let second = album.path("Artist - Album - 01 - One.flac");
    Audio::noise(AudioFormat::CD, LENGTH, 35).write_flac(&album.path("first.flac"));
    Audio::noise(AudioFormat::CD, LENGTH, 36).write_flac(&second);
    CueSheet::album(vec![
        CueFile::wave("first.flac", vec![CueTrack::audio("One", 0)]),
        CueFile::wave(
            "Artist - Album - 01 - One.flac",
            vec![CueTrack::audio("Two", 0)],
        ),
    ])
    .write(&album.path("image.cue"));
    let before = files(album.dir());

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    assert_eq!(
        outcome.message,
        Some(format!(
            "track {} would be written over audio referenced by a cue",
            second.display()
        ))
    );
    assert!(
        files(album.dir()) == before,
        "a refused split must leave the directory as it was"
    );
}

async fn split_titles(titles: [&str; 3], names: [&str; 3]) {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 25);
    audio.write_flac(&album.path("image.flac"));
    CueSheet::album(vec![CueFile::wave(
        "image.flac",
        vec![
            CueTrack::audio(titles[0], 0),
            CueTrack::audio(titles[1], SECOND_START),
            CueTrack::audio(titles[2], THIRD_START),
        ],
    )])
    .write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(
        &outcome,
        album.dir(),
        &[
            ExpectedTrack::new(names[0], &audio, 0..SECOND_START),
            ExpectedTrack::new(names[1], &audio, SECOND_START..THIRD_START),
            ExpectedTrack::to_end(names[2], &audio, THIRD_START),
        ],
    );
}

#[tokio::test]
async fn keeps_unicode_letters_in_track_names() {
    split_titles(
        ["Частина перша", "東京の夜", "Ελληνικά"],
        [
            "Artist - Album - 01 - Частина перша.flac",
            "Artist - Album - 02 - 東京の夜.flac",
            "Artist - Album - 03 - Ελληνικά.flac",
        ],
    )
    .await;
}

#[tokio::test]
async fn normalises_typographic_punctuation_in_track_names() {
    split_titles(
        ["Curly “Double” and ‘Single’", "En – Em — Dash", "Wait…"],
        [
            "Artist - Album - 01 - Curly 'Double' and 'Single'.flac",
            "Artist - Album - 02 - En - Em - Dash.flac",
            "Artist - Album - 03 - Wait....flac",
        ],
    )
    .await;
}

#[tokio::test]
async fn replaces_characters_file_systems_reject_in_track_names() {
    split_titles(
        ["What? Why*", "A<B>C:D", "Pipe | Back\\slash / Slash"],
        [
            "Artist - Album - 01 - What_ Why_.flac",
            "Artist - Album - 02 - A_B_C_D.flac",
            "Artist - Album - 03 - Pipe _ Back_slash - Slash.flac",
        ],
    )
    .await;
}

#[tokio::test]
async fn collapses_replaced_runs_and_trims_the_edges_of_track_names() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 29);
    audio.write_flac(&album.path("image.flac"));
    CueSheet::album(vec![CueFile::wave(
        "image.flac",
        vec![
            CueTrack::audio("?Edge?", 0),
            CueTrack::audio("Run??Of**Marks", SECOND_START),
            CueTrack::audio(" Kept__Underscores ", THIRD_START),
        ],
    )])
    .write(&album.path("image.cue"));

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            naming: "%t".to_owned(),
            ..SplitterSettings::default()
        },
    )
    .await
    .expect("the split runs");

    assert_split(
        &outcome,
        album.dir(),
        &[
            ExpectedTrack::new("Edge_.flac", &audio, 0..SECOND_START),
            ExpectedTrack::new("Run_Of_Marks.flac", &audio, SECOND_START..THIRD_START),
            ExpectedTrack::to_end("Kept__Underscores .flac", &audio, THIRD_START),
        ],
    );
}

#[tokio::test]
async fn fails_when_two_titles_sanitise_to_the_same_track_name() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 26).write_flac(&album.path("image.flac"));
    CueSheet::album(vec![CueFile::wave(
        "image.flac",
        vec![
            CueTrack::audio("Same?", 0),
            CueTrack::audio("Same*", SECOND_START),
            CueTrack::audio("Other", THIRD_START),
        ],
    )])
    .write(&album.path("image.cue"));

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            naming: "%t".to_owned(),
            ..SplitterSettings::default()
        },
    )
    .await
    .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    let message = outcome.message.as_deref().unwrap_or_default();
    assert!(
        message.contains("sanitize to the same path"),
        "the failure must name the clash, got {message:?}"
    );
}

#[tokio::test]
async fn names_tracks_by_the_configured_pattern() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 27);
    audio.write_flac(&album.path("image.flac"));
    let mut sheet = three_tracks("image.flac");
    sheet.performer = None;
    sheet.write(&album.path("image.cue"));

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            naming: "%n. %t (%a by %p)".to_owned(),
            ..SplitterSettings::default()
        },
    )
    .await
    .expect("the split runs");

    assert_split(
        &outcome,
        album.dir(),
        &[
            ExpectedTrack::new("01. One (Album by ).flac", &audio, 0..SECOND_START),
            ExpectedTrack::new(
                "02. Two (Album by ).flac",
                &audio,
                SECOND_START..THIRD_START,
            ),
            ExpectedTrack::to_end("03. Three (Album by ).flac", &audio, THIRD_START),
        ],
    );
}

#[tokio::test]
async fn leaves_the_source_audio_and_cue_as_they_were() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 28);
    audio.write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    let before = (
        fs::read(album.path("image.flac")).expect("the source is readable"),
        fs::read(album.path("image.cue")).expect("the cue is readable"),
    );

    split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(
        (
            fs::read(album.path("image.flac")).expect("the source is readable"),
            fs::read(album.path("image.cue")).expect("the cue is readable"),
        ),
        before
    );
    assert_eq!(
        entries(album.dir()),
        [
            "Artist - Album - 01 - One.flac",
            "Artist - Album - 02 - Two.flac",
            "Artist - Album - 03 - Three.flac",
            "image.cue",
            "image.flac",
        ]
    );
}

fn three_tracks_after_hidden_audio() -> CueSheet {
    CueSheet::album(vec![CueFile::wave(
        "image.flac",
        vec![
            CueTrack::audio("One", 33),
            CueTrack::audio("Two", SECOND_START),
            CueTrack::audio("Three", THIRD_START),
        ],
    )])
}

#[tokio::test]
async fn hidden_audio_before_track_one_is_discarded_by_default() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 8);
    audio.write_flac(&album.path("image.flac"));
    three_tracks_after_hidden_audio().write(&album.path("image.cue"));

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_split(
        &outcome,
        album.dir(),
        &[
            ExpectedTrack::new("Artist - Album - 01 - One.flac", &audio, 33..SECOND_START),
            ExpectedTrack::new(
                "Artist - Album - 02 - Two.flac",
                &audio,
                SECOND_START..THIRD_START,
            ),
            ExpectedTrack::to_end("Artist - Album - 03 - Three.flac", &audio, THIRD_START),
        ],
    );
}

#[tokio::test]
async fn hidden_audio_before_track_one_becomes_track_00_when_kept() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 9);
    audio.write_flac(&album.path("image.flac"));
    three_tracks_after_hidden_audio().write(&album.path("image.cue"));

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            pregap: Pregap::Keep,
            ..SplitterSettings::default()
        },
    )
    .await
    .expect("the split runs");

    assert_split(
        &outcome,
        album.dir(),
        &[
            ExpectedTrack::new("Artist - Album - 00 - pregap.flac", &audio, 0..33),
            ExpectedTrack::new("Artist - Album - 01 - One.flac", &audio, 33..SECOND_START),
            ExpectedTrack::new(
                "Artist - Album - 02 - Two.flac",
                &audio,
                SECOND_START..THIRD_START,
            ),
            ExpectedTrack::to_end("Artist - Album - 03 - Three.flac", &audio, THIRD_START),
        ],
    );
}

#[tokio::test]
async fn audio_before_the_first_track_of_a_later_file_is_never_written() {
    for pregap in [Pregap::Discard, Pregap::Keep] {
        let album = Album::new();
        let first = Audio::noise(AudioFormat::CD, LENGTH, 10);
        let second = Audio::noise(AudioFormat::CD, LENGTH, 11);
        first.write_flac(&album.path("first.flac"));
        second.write_flac(&album.path("second.flac"));
        CueSheet::album(vec![
            CueFile::wave("first.flac", vec![CueTrack::audio("One", 0)]),
            CueFile::wave(
                "second.flac",
                vec![
                    CueTrack::audio("Two", 40),
                    CueTrack::audio("Three", SECOND_START),
                ],
            ),
        ])
        .write(&album.path("image.cue"));

        let outcome = split(
            &album.path("image.cue"),
            &SplitterSettings {
                pregap,
                ..SplitterSettings::default()
            },
        )
        .await
        .expect("the split runs");

        assert_split(
            &outcome,
            album.dir(),
            &[
                ExpectedTrack::to_end("Artist - Album - 01 - One.flac", &first, 0),
                ExpectedTrack::new("Artist - Album - 02 - Two.flac", &second, 40..SECOND_START),
                ExpectedTrack::to_end("Artist - Album - 03 - Three.flac", &second, SECOND_START),
            ],
        );
    }
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    entries(dir)
        .into_iter()
        .map(|name| {
            let bytes =
                fs::read(dir.join(&name)).unwrap_or_else(|err| panic!("cannot read {name}: {err}"));
            (name, bytes)
        })
        .collect()
}

#[tokio::test]
async fn keeping_existing_tracks_skips_a_repeated_split() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 23).write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    let settings = SplitterSettings {
        existing_tracks: ExistingTracks::Keep,
        ..SplitterSettings::default()
    };
    split(&album.path("image.cue"), &settings)
        .await
        .expect("the first split runs");
    let before = files(album.dir());

    let outcome = split(&album.path("image.cue"), &settings)
        .await
        .expect("the second split runs");

    assert_eq!(
        outcome.status,
        SplitStatus::TracksExist,
        "outcome {outcome:?}"
    );
    assert!(outcome.tracks.is_empty(), "outcome {outcome:?}");
    assert!(
        files(album.dir()) == before,
        "a skipped split must leave the directory as it was"
    );
}

#[tokio::test]
async fn keeping_existing_tracks_skips_a_split_when_one_track_exists() {
    let album = Album::new();
    Audio::noise(AudioFormat::CD, LENGTH, 24).write_flac(&album.path("image.flac"));
    three_tracks("image.flac").write(&album.path("image.cue"));
    fs::write(album.path("Artist - Album - 02 - Two.flac"), b"kept")
        .expect("an existing track can be written");
    let before = files(album.dir());

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            existing_tracks: ExistingTracks::Keep,
            ..SplitterSettings::default()
        },
    )
    .await
    .expect("the split runs");

    assert_eq!(
        outcome.status,
        SplitStatus::TracksExist,
        "outcome {outcome:?}"
    );
    assert!(outcome.tracks.is_empty(), "outcome {outcome:?}");
    assert!(
        files(album.dir()) == before,
        "a skipped split must leave the directory as it was"
    );
}

#[tokio::test]
async fn partial_names_never_replace_source_audio_or_existing_files() {
    let album = Album::new();
    let audio = Audio::noise(AudioFormat::CD, LENGTH, 37);
    audio.write_flac(&album.path(".splittarr-2.partial"));
    three_tracks(".splittarr-2.partial").write(&album.path("image.cue"));
    fs::write(album.path(".splittarr-1.partial"), b"half-written")
        .expect("the leftover of an interrupted split can be written");

    let original = fs::read(album.path(".splittarr-2.partial")).unwrap();

    let outcome = split(
        &album.path("image.cue"),
        &SplitterSettings {
            existing_tracks: ExistingTracks::Keep,
            ..SplitterSettings::default()
        },
    )
    .await
    .expect("the split runs");

    assert_split(&outcome, album.dir(), &three_expected_tracks(&audio));
    assert_eq!(
        fs::read(album.path(".splittarr-2.partial")).unwrap(),
        original
    );
    assert_eq!(
        fs::read(album.path(".splittarr-1.partial")).unwrap(),
        b"half-written"
    );
    assert_eq!(
        entries(album.dir()),
        [
            ".splittarr-1.partial",
            ".splittarr-2.partial",
            "Artist - Album - 01 - One.flac",
            "Artist - Album - 02 - Two.flac",
            "Artist - Album - 03 - Three.flac",
            "image.cue",
        ]
    );
}

#[tokio::test]
async fn a_failed_split_leaves_the_tracks_of_an_earlier_one_as_they_were() {
    let album = Album::new();
    let image = album.path("image.flac");
    Audio::noise(AudioFormat::CD, LENGTH, 38).write_flac(&image);
    let whole = fs::read(&image).expect("the image is readable");
    write_file(&image, &whole[..whole.len() * 2 / 3]);
    three_tracks("image.flac").write(&album.path("image.cue"));
    let track = album.path("Artist - Album - 01 - One.flac");
    fs::write(&track, b"earlier").expect("an existing track can be written");

    let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
        .await
        .expect("the split runs");

    assert_eq!(outcome.status, SplitStatus::Failed, "outcome {outcome:?}");
    assert!(!outcome.tracks.contains(&track), "outcome {outcome:?}");
    assert_eq!(fs::read(&track).expect("the track is readable"), b"earlier");
}

mod pending {
    use std::path::{Path, PathBuf};

    use splittarr::domain::SplitStatus;

    use crate::common::audio::{uncompressed, Audio, AudioFormat, WavHeader};
    use crate::common::splitter::{split, SplitterSettings};

    use super::{three_tracks, Album, LENGTH, SECOND_START, THIRD_START};

    async fn split_into_its_own_format(image: &str, write: impl FnOnce(&Path)) {
        let album = Album::new();
        write(&album.path(image));
        three_tracks(image).write(&album.path("image.cue"));

        let outcome = split(&album.path("image.cue"), &SplitterSettings::default())
            .await
            .expect("the split runs");

        assert_eq!(
            (outcome.status, outcome.message.as_deref()),
            (SplitStatus::Split, None),
            "outcome {outcome:?}"
        );
        let extension = Path::new(image)
            .extension()
            .and_then(|extension| extension.to_str())
            .expect("the image is named with an extension");
        let tracks = [
            ("One", 0..SECOND_START),
            ("Two", SECOND_START..THIRD_START),
            ("Three", THIRD_START..LENGTH),
        ];
        let named: Vec<PathBuf> = tracks
            .iter()
            .enumerate()
            .map(|(position, (title, _))| {
                album.path(&format!(
                    "Artist - Album - {:02} - {title}.{extension}",
                    position + 1
                ))
            })
            .collect();
        assert_eq!(outcome.tracks, named, "the tracks the split reports");
        let source = uncompressed(&album.path(image)).expect("the image reads back");
        let bytes_per_cd_frame = source.data.len() / LENGTH as usize;
        for (path, (_, cd_frames)) in named.iter().zip(tracks) {
            let track = uncompressed(path)
                .unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()));
            assert_eq!(track.format, source.format, "format of {}", path.display());
            let bytes = cd_frames.start as usize * bytes_per_cd_frame
                ..cd_frames.end as usize * bytes_per_cd_frame;
            assert!(
                track.data == source.data[bytes.clone()],
                "{} must hold exactly bytes {bytes:?} of its image",
                path.display()
            );
        }
    }

    #[tokio::test]
    #[ignore = "pending: the in-process splitter cuts WAV into WAV"]
    async fn splits_16_bit_44100_pcm_wav_into_wav() {
        split_into_its_own_format("image.wav", |path| {
            Audio::noise(AudioFormat::CD, LENGTH, 2).write_wav(path, WavHeader::Pcm)
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "pending: the in-process splitter cuts WAV into WAV"]
    async fn splits_24_bit_96000_pcm_wav_into_wav() {
        let format = AudioFormat {
            bits_per_sample: 24,
            sample_rate: 96_000,
            channels: 2,
        };
        split_into_its_own_format("image.wav", |path| {
            Audio::noise(format, LENGTH, 3).write_wav(path, WavHeader::Pcm)
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "pending: the in-process splitter cuts WAVE_FORMAT_EXTENSIBLE WAV into WAV"]
    async fn splits_extensible_wav_into_wav() {
        let format = AudioFormat {
            bits_per_sample: 24,
            sample_rate: 96_000,
            channels: 2,
        };
        split_into_its_own_format("image.wav", |path| {
            Audio::noise(format, LENGTH, 5).write_wav(path, WavHeader::Extensible)
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "pending: the in-process splitter cuts floating-point WAV into WAV"]
    async fn splits_floating_point_wav_into_wav() {
        split_into_its_own_format("image.wav", |path| {
            Audio::noise(AudioFormat::CD, LENGTH, 6).write_float_wav(path)
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "pending: the in-process splitter cuts AIFF into AIFF"]
    async fn splits_aiff_into_aiff() {
        split_into_its_own_format("image.aiff", |path| {
            Audio::noise(AudioFormat::CD, LENGTH, 7).write_aiff(path)
        })
        .await;
    }
}
