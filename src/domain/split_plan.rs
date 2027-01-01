//! Plans where a CUE sheet's audio is cut: the sample range and file name of every track.

use std::collections::HashMap;
use std::ops::Range;
use std::str::FromStr;

use thiserror::Error;

use crate::domain::{
    AudioEncoding, AudioFormat, CdFrames, ParsedCue, ParsedCueFile, ParsedCueTrack,
};

const TRACK_ENCODING: AudioEncoding = AudioEncoding::Flac;
const PREGAP_NUMBER: &str = "00";
const PREGAP_TITLE: &str = "pregap";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TrackNaming {
    parts: Vec<NamePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
enum NamePart {
    Literal(String),
    Performer,
    Album,
    Number,
    Title,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TrackNamingError {
    #[error(
        "track name format {format:?} has the unknown placeholder %{placeholder}; the placeholders are %p, %a, %n, %t and %%"
    )]
    UnknownPlaceholder { format: String, placeholder: char },
    #[error("track name format {format:?} ends inside a placeholder")]
    UnfinishedPlaceholder { format: String },
}

impl FromStr for TrackNaming {
    type Err = TrackNamingError;

    fn from_str(format: &str) -> Result<Self, Self::Err> {
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut chars = format.chars();
        while let Some(ch) = chars.next() {
            if ch != '%' {
                literal.push(ch);
                continue;
            }
            let part = match chars.next() {
                Some('%') => {
                    literal.push('%');
                    continue;
                }
                Some('p') => NamePart::Performer,
                Some('a') => NamePart::Album,
                Some('n') => NamePart::Number,
                Some('t') => NamePart::Title,
                Some(placeholder) => {
                    return Err(TrackNamingError::UnknownPlaceholder {
                        format: format.to_owned(),
                        placeholder,
                    });
                }
                None => {
                    return Err(TrackNamingError::UnfinishedPlaceholder {
                        format: format.to_owned(),
                    });
                }
            };
            if !literal.is_empty() {
                parts.push(NamePart::Literal(std::mem::take(&mut literal)));
            }
            parts.push(part);
        }
        if !literal.is_empty() {
            parts.push(NamePart::Literal(literal));
        }
        Ok(Self { parts })
    }
}

impl TrackNaming {
    fn stem(&self, cue: &ParsedCue, track: &ParsedCueTrack) -> String {
        let mut name = String::new();
        for part in &self.parts {
            match part {
                NamePart::Literal(literal) => name.push_str(literal),
                NamePart::Performer => name.push_str(
                    track
                        .performer
                        .as_deref()
                        .or(cue.performer.as_deref())
                        .unwrap_or_default(),
                ),
                NamePart::Album => name.push_str(cue.title.as_deref().unwrap_or_default()),
                NamePart::Number => name.push_str(&format!("{:0>2}", track.number)),
                NamePart::Title => name.push_str(track.title.as_deref().unwrap_or_default()),
            }
        }
        name
    }
}

/// Audio before a FILE's first INDEX 01 is never part of a track; `Keep` writes as 00 that of the
/// first FILE with audio tracks, unless a data track comes first in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Pregap {
    Discard,
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitPlan {
    pub has_pregap: bool,
    pub files: Vec<PlannedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub source_name: String,
    pub track_encoding: AudioEncoding,
    pub tracks: Vec<PlannedTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTrack {
    pub file_name: String,
    pub samples: Range<u64>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SplitPlanError {
    #[error("track {track} of {file} has no INDEX 01")]
    IndexMissing { file: String, track: String },
    #[error(
        "track {track} of {file} starts at sample {start}, which is not after the previous track at sample {previous}"
    )]
    StartNotAfterPrevious {
        file: String,
        track: String,
        start: u64,
        previous: u64,
    },
    #[error(
        "track {track} of {file} starts at sample {start}, but the audio ends at sample {total_samples}"
    )]
    StartPastEnd {
        file: String,
        track: String,
        start: u64,
        total_samples: u64,
    },
    #[error("track {track} of {file} has no name to be written under")]
    NameEmpty { file: String, track: String },
    #[error(
        "multiple generated tracks sanitize to the same path: {file_name} (tracks {first} and {second})"
    )]
    NameDuplicated {
        first: String,
        second: String,
        file_name: String,
    },
}

/// Panics when `formats` does not hold exactly one format per FILE of `cue` that has an audio
/// track, in cue order.
pub fn plan_split(
    cue: &ParsedCue,
    formats: &[AudioFormat],
    naming: &TrackNaming,
    pregap: Pregap,
) -> Result<SplitPlan, SplitPlanError> {
    assert_eq!(
        cue.files
            .iter()
            .filter(|file| file.has_audio_tracks())
            .count(),
        formats.len(),
        "the caller must inspect one audio format per FILE of the cue that has an audio track"
    );

    let mut formats = formats.iter();
    let mut names = PlannedNames::default();
    let mut has_pregap = false;
    let mut first_audio_file = true;
    let mut files = Vec::with_capacity(cue.files.len());
    for file in cue.files.iter().filter(|file| file.has_audio_tracks()) {
        let format = formats
            .next()
            .expect("one format per FILE with an audio track was asserted above");
        let starts = track_starts(file, format)?;
        let mut tracks = Vec::new();
        for (position, track) in file.tracks.iter().enumerate() {
            if !track.is_audio {
                continue;
            }
            if position == 0 && first_audio_file && pregap == Pregap::Keep && starts[0] > 0 {
                has_pregap = true;
                tracks.push(PlannedTrack {
                    file_name: names.claim(cue, file, &pregap_track(), naming)?,
                    samples: 0..starts[0],
                });
            }
            let end = starts
                .get(position + 1)
                .copied()
                .unwrap_or(format.total_samples)
                .min(format.total_samples);
            tracks.push(PlannedTrack {
                file_name: names.claim(cue, file, track, naming)?,
                samples: starts[position]..end,
            });
        }
        first_audio_file = false;
        files.push(PlannedFile {
            source_name: file.name.clone(),
            track_encoding: TRACK_ENCODING,
            tracks,
        });
    }

    Ok(SplitPlan { files, has_pregap })
}

fn pregap_track() -> ParsedCueTrack {
    ParsedCueTrack {
        number: PREGAP_NUMBER.to_owned(),
        title: Some(PREGAP_TITLE.to_owned()),
        performer: None,
        is_audio: true,
        index_01: Some(CdFrames(0)),
    }
}

#[derive(Default)]
struct PlannedNames {
    owners: HashMap<String, String>,
}

impl PlannedNames {
    fn claim(
        &mut self,
        cue: &ParsedCue,
        file: &ParsedCueFile,
        track: &ParsedCueTrack,
        naming: &TrackNaming,
    ) -> Result<String, SplitPlanError> {
        let stem = naming.stem(cue, track);
        if sanitize_file_name(&stem).is_empty() {
            return Err(SplitPlanError::NameEmpty {
                file: file.name.clone(),
                track: track.number.clone(),
            });
        }
        let file_name = sanitize_file_name(&format!("{stem}.{}", TRACK_ENCODING.extension()));
        if let Some(first) = self.owners.insert(file_name.clone(), track.number.clone()) {
            return Err(SplitPlanError::NameDuplicated {
                first,
                second: track.number.clone(),
                file_name,
            });
        }
        Ok(file_name)
    }
}

fn track_starts(file: &ParsedCueFile, format: &AudioFormat) -> Result<Vec<u64>, SplitPlanError> {
    let mut starts: Vec<u64> = Vec::with_capacity(file.tracks.len());
    for track in &file.tracks {
        let index = track.index_01.ok_or_else(|| SplitPlanError::IndexMissing {
            file: file.name.clone(),
            track: track.number.clone(),
        })?;
        let start = index.to_samples(format.sample_rate);
        if let Some(&previous) = starts.last() {
            if start <= previous {
                return Err(SplitPlanError::StartNotAfterPrevious {
                    file: file.name.clone(),
                    track: track.number.clone(),
                    start,
                    previous,
                });
            }
        }
        if track.is_audio && start >= format.total_samples {
            return Err(SplitPlanError::StartPastEnd {
                file: file.name.clone(),
                track: track.number.clone(),
                start,
                total_samples: format.total_samples,
            });
        }
        starts.push(start);
    }
    Ok(starts)
}

fn sanitize_file_name(value: &str) -> String {
    let mut sanitized = String::with_capacity(value.len());
    let mut previous_was_underscore = false;
    for ch in value.chars() {
        match replacement_for(ch) {
            Replacement::Char(ch) => {
                sanitized.push(ch);
                previous_was_underscore = false;
            }
            Replacement::Str(value) => {
                sanitized.push_str(value);
                previous_was_underscore = false;
            }
            Replacement::Underscore => {
                if !previous_was_underscore {
                    sanitized.push('_');
                    previous_was_underscore = true;
                }
            }
        }
    }
    sanitized
        .trim_matches(|ch| ch == ' ' || ch == '_')
        .to_owned()
}

enum Replacement {
    Char(char),
    Str(&'static str),
    Underscore,
}

fn replacement_for(ch: char) -> Replacement {
    match ch {
        '\u{2018}' | '\u{2019}' => Replacement::Char('\''),
        '\u{201C}' | '\u{201D}' => Replacement::Char('\''),
        '\u{2013}' | '\u{2014}' | '/' => Replacement::Char('-'),
        '\u{2026}' => Replacement::Str("..."),
        '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*' => Replacement::Underscore,
        _ if ch.is_control() => Replacement::Underscore,
        _ => Replacement::Char(ch),
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::{
        plan_split, sanitize_file_name, PlannedTrack, Pregap, SplitPlanError, TrackNaming,
        TrackNamingError,
    };
    use crate::domain::{
        AudioEncoding, AudioFormat, CdFrames, ParsedCue, ParsedCueFile, ParsedCueTrack,
    };

    const SECOND: u64 = CdFrames::PER_SECOND;

    fn naming(format: &str) -> TrackNaming {
        format.parse().expect("the test format is valid")
    }

    fn audio(sample_rate: u32, seconds: u64) -> AudioFormat {
        AudioFormat {
            encoding: AudioEncoding::Flac,
            sample_rate,
            channels: 2,
            bits_per_sample: 16,
            total_samples: u64::from(sample_rate) * seconds,
        }
    }

    fn track(number: &str, title: &str, index_01: u64) -> ParsedCueTrack {
        ParsedCueTrack {
            number: number.into(),
            title: Some(title.into()),
            performer: None,
            is_audio: true,
            index_01: Some(CdFrames(index_01)),
        }
    }

    fn data_track(number: &str, index_01: u64) -> ParsedCueTrack {
        ParsedCueTrack {
            is_audio: false,
            ..track(number, "Data", index_01)
        }
    }

    fn file(name: &str, tracks: Vec<ParsedCueTrack>) -> ParsedCueFile {
        ParsedCueFile {
            name: name.into(),
            tracks,
        }
    }

    fn cue(files: Vec<ParsedCueFile>) -> ParsedCue {
        ParsedCue {
            title: Some("Album".into()),
            performer: Some("Artist".into()),
            files,
        }
    }

    fn planned(file_name: &str, samples: Range<u64>) -> (String, Range<u64>) {
        (file_name.into(), samples)
    }

    fn cuts(tracks: &[PlannedTrack]) -> Vec<(String, Range<u64>)> {
        tracks
            .iter()
            .map(|track| (track.file_name.clone(), track.samples.clone()))
            .collect()
    }

    fn three_track_cue() -> ParsedCue {
        cue(vec![file(
            "album.flac",
            vec![
                track("01", "One", 0),
                track("02", "Two", 3 * SECOND + 37),
                track("03", "Three", 10 * SECOND),
            ],
        )])
    }

    #[test]
    fn cuts_the_same_cue_at_the_same_instants_for_44100_and_192000() {
        let cue = three_track_cue();

        let cd = plan_split(
            &cue,
            &[audio(44_100, 20)],
            &naming("%n - %t"),
            Pregap::Discard,
        )
        .expect("the cue plans");
        let hi_res = plan_split(
            &cue,
            &[audio(192_000, 20)],
            &naming("%n - %t"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        assert_eq!(
            cuts(&cd.files[0].tracks),
            vec![
                planned("01 - One.flac", 0..154_056),
                planned("02 - Two.flac", 154_056..441_000),
                planned("03 - Three.flac", 441_000..882_000),
            ]
        );
        assert_eq!(
            cuts(&hi_res.files[0].tracks),
            vec![
                planned("01 - One.flac", 0..670_720),
                planned("02 - Two.flac", 670_720..1_920_000),
                planned("03 - Three.flac", 1_920_000..3_840_000),
            ]
        );
        assert_eq!(cd.files[0].source_name, "album.flac");
    }

    #[test]
    fn planned_tracks_cover_the_whole_file_without_gap_or_overlap() {
        let plan = plan_split(
            &three_track_cue(),
            &[audio(96_000, 20)],
            &naming("%n"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        let tracks = &plan.files[0].tracks;
        assert_eq!(tracks.first().expect("a track").samples.start, 0);
        assert_eq!(tracks.last().expect("a track").samples.end, 96_000 * 20);
        for pair in tracks.windows(2) {
            assert_eq!(pair[0].samples.end, pair[1].samples.start);
        }
    }

    fn hidden_audio_cue() -> ParsedCue {
        cue(vec![file(
            "album.flac",
            vec![track("01", "One", 3 * SECOND + 37), track("02", "Two", 600)],
        )])
    }

    #[test]
    fn discarded_pregap_starts_the_first_track_at_its_index() {
        let plan = plan_split(
            &hidden_audio_cue(),
            &[audio(44_100, 20)],
            &naming("%n"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        assert_eq!(
            cuts(&plan.files[0].tracks),
            vec![
                planned("01.flac", 154_056..352_800),
                planned("02.flac", 352_800..882_000)
            ]
        );
    }

    #[test]
    fn kept_pregap_becomes_track_00_before_the_first_track() {
        let plan = plan_split(
            &hidden_audio_cue(),
            &[audio(44_100, 20)],
            &naming("%p - %a - %n - %t"),
            Pregap::Keep,
        )
        .expect("the cue plans");

        assert_eq!(
            cuts(&plan.files[0].tracks),
            vec![
                planned("Artist - Album - 00 - pregap.flac", 0..154_056),
                planned("Artist - Album - 01 - One.flac", 154_056..352_800),
                planned("Artist - Album - 02 - Two.flac", 352_800..882_000)
            ]
        );
    }

    #[test]
    fn a_first_track_at_index_zero_has_no_pregap_to_keep() {
        let plan = plan_split(
            &three_track_cue(),
            &[audio(44_100, 20)],
            &naming("%n"),
            Pregap::Keep,
        )
        .expect("the cue plans");

        assert_eq!(plan.files[0].tracks[0].file_name, "01.flac");
    }

    #[test]
    fn single_track_spans_the_file_from_its_index() {
        let cue = cue(vec![file("album.flac", vec![track("01", "One", 150)])]);

        let plan = plan_split(&cue, &[audio(44_100, 20)], &naming("%n"), Pregap::Discard)
            .expect("the cue plans");

        assert_eq!(
            cuts(&plan.files[0].tracks),
            vec![planned("01.flac", 88_200..882_000)]
        );
    }

    #[test]
    fn every_file_is_cut_against_its_own_length_and_rate() {
        let cue = cue(vec![
            file(
                "side-a.flac",
                vec![track("01", "One", 0), track("02", "Two", 2 * SECOND)],
            ),
            file(
                "side-b.wav",
                vec![
                    track("03", "Three", SECOND),
                    track("04", "Four", 4 * SECOND),
                ],
            ),
        ]);

        let plan = plan_split(
            &cue,
            &[audio(192_000, 5), audio(44_100, 9)],
            &naming("%n"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        assert_eq!(plan.files.len(), 2);
        assert_eq!(
            cuts(&plan.files[0].tracks),
            vec![
                planned("01.flac", 0..384_000),
                planned("02.flac", 384_000..960_000)
            ]
        );
        assert_eq!(plan.files[1].source_name, "side-b.wav");
        assert_eq!(
            cuts(&plan.files[1].tracks),
            vec![
                planned("03.flac", 44_100..176_400),
                planned("04.flac", 176_400..396_900)
            ]
        );
    }

    #[test]
    fn last_track_may_be_a_single_sample() {
        let format = AudioFormat {
            total_samples: 44_100 + 1,
            ..audio(44_100, 0)
        };
        let cue = cue(vec![file(
            "album.flac",
            vec![track("01", "One", 0), track("02", "Two", SECOND)],
        )]);

        let plan =
            plan_split(&cue, &[format], &naming("%n"), Pregap::Discard).expect("the cue plans");

        assert_eq!(plan.files[0].tracks[1].samples, 44_100..44_101);
    }

    #[test]
    fn data_tracks_bound_their_neighbours_but_are_not_cut() {
        let leading = cue(vec![file(
            "album.flac",
            vec![data_track("01", 0), track("02", "Two", 5 * SECOND)],
        )]);
        let middle = cue(vec![file(
            "album.flac",
            vec![
                track("01", "One", 0),
                data_track("02", 5 * SECOND),
                track("03", "Three", 8 * SECOND),
            ],
        )]);
        let trailing = cue(vec![file(
            "album.flac",
            vec![track("01", "One", 0), data_track("02", 5 * SECOND)],
        )]);
        let format = [audio(44_100, 10)];
        let plan = |cue: &ParsedCue| {
            plan_split(cue, &format, &naming("%n"), Pregap::Discard).expect("the cue plans")
        };

        assert_eq!(
            cuts(&plan(&leading).files[0].tracks),
            vec![planned("02.flac", 220_500..441_000)]
        );
        assert_eq!(
            cuts(&plan(&middle).files[0].tracks),
            vec![
                planned("01.flac", 0..220_500),
                planned("03.flac", 352_800..441_000)
            ]
        );
        assert_eq!(
            cuts(&plan(&trailing).files[0].tracks),
            vec![planned("01.flac", 0..220_500)]
        );
    }

    #[test]
    fn a_data_track_at_or_past_the_end_leaves_the_last_audio_track_the_rest_of_the_file() {
        for data_start in [10 * SECOND, 60 * SECOND] {
            let cue = cue(vec![file(
                "album.flac",
                vec![
                    track("01", "One", 0),
                    track("02", "Two", 5 * SECOND),
                    data_track("03", data_start),
                ],
            )]);

            let plan = plan_split(&cue, &[audio(44_100, 10)], &naming("%n"), Pregap::Discard)
                .expect("the cue plans");

            assert_eq!(
                cuts(&plan.files[0].tracks),
                vec![
                    planned("01.flac", 0..220_500),
                    planned("02.flac", 220_500..441_000)
                ],
                "data track at CD frame {data_start}"
            );
        }
    }

    #[test]
    fn a_leading_data_track_is_not_a_pregap_to_keep() {
        for data_start in [0, 2 * SECOND] {
            let cue = cue(vec![file(
                "album.flac",
                vec![data_track("01", data_start), track("02", "Two", 5 * SECOND)],
            )]);

            let plan = plan_split(&cue, &[audio(44_100, 10)], &naming("%n"), Pregap::Keep)
                .expect("the cue plans");

            assert_eq!(
                cuts(&plan.files[0].tracks),
                vec![planned("02.flac", 220_500..441_000)],
                "data track at CD frame {data_start}"
            );
        }
    }

    #[test]
    fn a_kept_pregap_comes_from_the_first_file_with_audio_tracks() {
        let cue = cue(vec![
            file("data.bin", vec![data_track("01", 0)]),
            file("album.flac", vec![track("02", "Two", 2 * SECOND)]),
        ]);

        let plan = plan_split(&cue, &[audio(44_100, 10)], &naming("%n"), Pregap::Keep)
            .expect("the cue plans");

        assert_eq!(
            cuts(&plan.files[0].tracks),
            vec![
                planned("00.flac", 0..88_200),
                planned("02.flac", 88_200..441_000)
            ]
        );
    }

    #[test]
    fn a_file_holding_only_data_tracks_is_left_out_of_the_plan() {
        let cue = cue(vec![
            file("data.bin", vec![data_track("01", 0)]),
            file("album.flac", vec![track("02", "Two", 0)]),
        ]);

        let plan = plan_split(&cue, &[audio(44_100, 1)], &naming("%n"), Pregap::Discard)
            .expect("the cue plans");

        assert_eq!(
            plan.files
                .iter()
                .map(|file| file.source_name.as_str())
                .collect::<Vec<_>>(),
            ["album.flac"]
        );
        assert_eq!(
            cuts(&plan.files[0].tracks),
            vec![planned("02.flac", 0..44_100)]
        );
    }

    #[test]
    fn a_pcm_wav_source_is_planned_into_flac_tracks() {
        let cue = cue(vec![file(
            "album.wav",
            vec![track("01", "One", 0), track("02", "Two", SECOND)],
        )]);
        let wav = AudioFormat {
            encoding: AudioEncoding::PcmWav,
            ..audio(44_100, 2)
        };

        let plan =
            plan_split(&cue, &[wav], &naming("%n - %t"), Pregap::Discard).expect("the cue plans");

        assert_eq!(plan.files[0].track_encoding, AudioEncoding::Flac);
        assert_eq!(
            cuts(&plan.files[0].tracks),
            vec![
                planned("01 - One.flac", 0..44_100),
                planned("02 - Two.flac", 44_100..88_200)
            ]
        );
    }

    #[test]
    fn rejects_a_track_without_index_01_even_when_it_is_the_first() {
        let mut first = three_track_cue();
        first.files[0].tracks[0].index_01 = None;
        let mut later = three_track_cue();
        later.files[0].tracks[2].index_01 = None;

        assert_eq!(
            plan_split(&first, &[audio(44_100, 20)], &naming("%n"), Pregap::Discard),
            Err(SplitPlanError::IndexMissing {
                file: "album.flac".into(),
                track: "01".into(),
            })
        );
        assert_eq!(
            plan_split(&later, &[audio(44_100, 20)], &naming("%n"), Pregap::Discard),
            Err(SplitPlanError::IndexMissing {
                file: "album.flac".into(),
                track: "03".into(),
            })
        );
    }

    #[test]
    fn rejects_a_track_that_starts_before_or_with_the_previous_one() {
        let backwards = cue(vec![file(
            "album.flac",
            vec![
                track("01", "One", 0),
                track("02", "Two", 600),
                track("03", "Three", 300),
            ],
        )]);
        let repeated = cue(vec![file(
            "album.flac",
            vec![track("01", "One", 300), track("02", "Two", 300)],
        )]);

        assert_eq!(
            plan_split(
                &backwards,
                &[audio(44_100, 20)],
                &naming("%n"),
                Pregap::Discard
            ),
            Err(SplitPlanError::StartNotAfterPrevious {
                file: "album.flac".into(),
                track: "03".into(),
                start: 176_400,
                previous: 352_800,
            })
        );
        assert_eq!(
            plan_split(
                &repeated,
                &[audio(44_100, 20)],
                &naming("%n"),
                Pregap::Discard
            ),
            Err(SplitPlanError::StartNotAfterPrevious {
                file: "album.flac".into(),
                track: "02".into(),
                start: 176_400,
                previous: 176_400,
            })
        );
    }

    #[test]
    fn rejects_a_track_that_starts_at_or_past_the_end_of_the_audio() {
        let at_end = cue(vec![file(
            "album.flac",
            vec![track("01", "One", 0), track("02", "Two", 20 * SECOND)],
        )]);
        let empty_audio = cue(vec![file("album.flac", vec![track("01", "One", 0)])]);

        assert_eq!(
            plan_split(
                &at_end,
                &[audio(44_100, 20)],
                &naming("%n"),
                Pregap::Discard
            ),
            Err(SplitPlanError::StartPastEnd {
                file: "album.flac".into(),
                track: "02".into(),
                start: 882_000,
                total_samples: 882_000,
            })
        );
        assert_eq!(
            plan_split(
                &empty_audio,
                &[audio(44_100, 0)],
                &naming("%n"),
                Pregap::Discard
            ),
            Err(SplitPlanError::StartPastEnd {
                file: "album.flac".into(),
                track: "01".into(),
                start: 0,
                total_samples: 0,
            })
        );
    }

    #[test]
    fn rejects_tracks_that_share_a_name_within_a_file_and_across_files() {
        let same_file = cue(vec![file(
            "album.flac",
            vec![track("01", "Intro", 0), track("02", "Intro", 300)],
        )]);
        let across_files = cue(vec![
            file("a.flac", vec![track("01", "Intro", 0)]),
            file("b.flac", vec![track("02", "Intro", 0)]),
        ]);

        assert_eq!(
            plan_split(
                &same_file,
                &[audio(44_100, 20)],
                &naming("%t"),
                Pregap::Discard
            ),
            Err(SplitPlanError::NameDuplicated {
                first: "01".into(),
                second: "02".into(),
                file_name: "Intro.flac".into(),
            })
        );
        assert_eq!(
            plan_split(
                &across_files,
                &[audio(44_100, 20), audio(44_100, 20)],
                &naming("%t"),
                Pregap::Discard
            ),
            Err(SplitPlanError::NameDuplicated {
                first: "01".into(),
                second: "02".into(),
                file_name: "Intro.flac".into(),
            })
        );
    }

    #[test]
    fn names_that_differ_only_in_case_are_different_tracks() {
        let cue = cue(vec![file(
            "album.flac",
            vec![track("01", "Intro", 0), track("02", "intro", 300)],
        )]);

        let plan = plan_split(&cue, &[audio(44_100, 20)], &naming("%t"), Pregap::Discard)
            .expect("the cue plans");

        assert_eq!(plan.files[0].tracks[1].file_name, "intro.flac");
    }

    #[test]
    fn rejects_tracks_whose_names_only_differ_before_sanitizing() {
        let cue = cue(vec![file(
            "album.flac",
            vec![
                track("01", "caf\u{2018}", 0),
                track("02", "caf\u{2019}", 300),
            ],
        )]);

        let error = plan_split(&cue, &[audio(44_100, 20)], &naming("%t"), Pregap::Discard)
            .expect_err("both names sanitize to caf'.flac");

        assert_eq!(
            error,
            SplitPlanError::NameDuplicated {
                first: "01".into(),
                second: "02".into(),
                file_name: "caf'.flac".into(),
            }
        );
        assert!(
            error
                .to_string()
                .contains("multiple generated tracks sanitize to the same path"),
            "{error}"
        );
    }

    #[test]
    fn rejects_a_kept_pregap_whose_name_a_track_already_takes() {
        let cue = cue(vec![file(
            "album.flac",
            vec![track("01", "pregap", 150), track("02", "Two", 600)],
        )]);

        assert_eq!(
            plan_split(&cue, &[audio(44_100, 20)], &naming("%t"), Pregap::Keep),
            Err(SplitPlanError::NameDuplicated {
                first: "00".into(),
                second: "01".into(),
                file_name: "pregap.flac".into(),
            })
        );
    }

    #[test]
    fn rejects_a_track_whose_name_sanitizes_to_nothing() {
        let mut untitled = three_track_cue();
        untitled.files[0].tracks[1].title = None;
        let mut only_reserved = three_track_cue();
        only_reserved.files[0].tracks[1].title = Some(" ?*: ".into());

        for cue in [untitled, only_reserved] {
            assert_eq!(
                plan_split(&cue, &[audio(44_100, 20)], &naming("%t"), Pregap::Discard),
                Err(SplitPlanError::NameEmpty {
                    file: "album.flac".into(),
                    track: "02".into(),
                })
            );
        }
    }

    #[test]
    #[should_panic(expected = "one audio format per FILE of the cue that has an audio track")]
    fn panics_when_the_formats_do_not_match_the_cue_files() {
        let _ = plan_split(&three_track_cue(), &[], &naming("%n"), Pregap::Discard);
    }

    #[test]
    fn names_a_track_from_every_placeholder() {
        let mut cue = three_track_cue();
        cue.files[0].tracks[0].performer = Some("Guest".into());

        let plan = plan_split(
            &cue,
            &[audio(44_100, 20)],
            &naming("%p - %a - %n - %t"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        assert_eq!(
            plan.files[0]
                .tracks
                .iter()
                .map(|track| track.file_name.as_str())
                .collect::<Vec<_>>(),
            [
                "Guest - Album - 01 - One.flac",
                "Artist - Album - 02 - Two.flac",
                "Artist - Album - 03 - Three.flac",
            ]
        );
    }

    #[test]
    fn missing_performer_and_album_leave_their_placeholders_empty() {
        let mut cue = three_track_cue();
        cue.performer = None;
        cue.title = None;

        let plan = plan_split(
            &cue,
            &[audio(44_100, 20)],
            &naming("%p - %a - %n - %t"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        assert_eq!(plan.files[0].tracks[0].file_name, "-  - 01 - One.flac");
    }

    #[test]
    fn percent_is_written_literally_and_placeholders_may_repeat() {
        let plan = plan_split(
            &three_track_cue(),
            &[audio(44_100, 20)],
            &naming("100%% %n%n%%t"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        assert_eq!(plan.files[0].tracks[0].file_name, "100% 0101%t.flac");
    }

    #[test]
    fn pads_a_short_track_number_and_keeps_a_long_one() {
        let cue = cue(vec![file(
            "album.flac",
            vec![track("7", "Seven", 0), track("123", "Long", 300)],
        )]);

        let plan = plan_split(&cue, &[audio(44_100, 20)], &naming("%n"), Pregap::Discard)
            .expect("the cue plans");

        assert_eq!(plan.files[0].tracks[0].file_name, "07.flac");
        assert_eq!(plan.files[0].tracks[1].file_name, "123.flac");
    }

    #[test]
    fn sanitizes_names_taken_from_the_cue() {
        let cue = cue(vec![file(
            "album.flac",
            vec![
                track("01", "AC/DC: Live?", 0),
                track("02", "\u{201C}Café\u{201D}\u{2014}déjà vu\u{2026}", 300),
                track("03", "..\\..\\etc", 600),
                track("04", "Вигадана Пісня", 900),
            ],
        )]);

        let plan = plan_split(
            &cue,
            &[audio(44_100, 20)],
            &naming("%n - %t"),
            Pregap::Discard,
        )
        .expect("the cue plans");

        assert_eq!(
            plan.files[0]
                .tracks
                .iter()
                .map(|track| track.file_name.as_str())
                .collect::<Vec<_>>(),
            [
                "01 - AC-DC_ Live_.flac",
                "02 - 'Café'-déjà vu....flac",
                "03 - .._.._etc.flac",
                "04 - Вигадана Пісня.flac",
            ]
        );
    }

    #[test]
    fn sanitizer_collapses_underscores_and_trims_edges() {
        assert_eq!(sanitize_file_name("  :* Track ?.flac  "), "Track _.flac");
        assert_eq!(sanitize_file_name("a\u{0}\t\nb"), "a_b");
    }

    #[test]
    fn rejects_a_format_with_an_unknown_or_unfinished_placeholder() {
        assert_eq!(
            "%n - %x".parse::<TrackNaming>(),
            Err(TrackNamingError::UnknownPlaceholder {
                format: "%n - %x".into(),
                placeholder: 'x',
            })
        );
        assert_eq!(
            "%n - %".parse::<TrackNaming>(),
            Err(TrackNamingError::UnfinishedPlaceholder {
                format: "%n - %".into(),
            })
        );
    }

    #[test]
    fn numbers_tracks_as_the_cue_does_when_the_disc_starts_with_a_data_track() {
        let mut tracks = vec![data_track("01", 0)];
        tracks.extend((2..=10).map(|number| track(&format!("{number:02}"), "Song", number * 75)));
        let cue = cue(vec![file("album.flac", tracks)]);

        let plan = plan_split(&cue, &[audio(44_100, 60)], &naming("%n"), Pregap::Discard)
            .expect("the cue plans");

        let last = plan.files[0].tracks.last().expect("a track");
        assert_eq!(last.file_name, "10.flac");
    }

    #[test]
    fn audio_before_the_first_index_of_a_later_file_is_never_cut_whatever_the_pregap_setting() {
        let cue = cue(vec![
            file("one.flac", vec![track("01", "One", 0)]),
            file(
                "two.flac",
                vec![track("02", "Two", 150), track("03", "Three", 600)],
            ),
        ]);

        for pregap in [Pregap::Discard, Pregap::Keep] {
            let plan = plan_split(
                &cue,
                &[audio(44_100, 20), audio(44_100, 20)],
                &naming("%n"),
                pregap,
            )
            .expect("the cue plans");

            assert_eq!(
                cuts(&plan.files[0].tracks),
                vec![planned("01.flac", 0..882_000)],
                "{pregap:?}"
            );
            assert_eq!(
                cuts(&plan.files[1].tracks),
                vec![
                    planned("02.flac", 88_200..352_800),
                    planned("03.flac", 352_800..882_000)
                ],
                "{pregap:?}"
            );
        }
    }
}
