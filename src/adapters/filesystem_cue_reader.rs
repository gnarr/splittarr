use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8};
use rcue::cue::{Cue, Track};
use rcue::parser::parse;

use crate::application::ports::{CueParsing, CueSheetReader};
use crate::domain::{CdFrames, ParsedCue, ParsedCueFile, ParsedCueTrack};

const UTF_8_BOM: &[u8] = b"\xEF\xBB\xBF";

#[derive(Debug, Clone)]
pub struct FilesystemCueReader {
    legacy_encodings: Arc<[&'static Encoding]>,
}

impl FilesystemCueReader {
    pub fn new<I, S>(labels: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut legacy_encodings: Vec<&'static Encoding> = Vec::new();
        for label in labels {
            let label = label.as_ref().trim();
            let encoding = Encoding::for_label_no_replacement(label.as_bytes())
                .ok_or_else(|| anyhow!("unsupported CUE legacy encoding label: {label:?}"))?;
            if encoding == UTF_8 || encoding == UTF_16LE || encoding == UTF_16BE {
                return Err(anyhow!(
                    "CUE legacy encoding {label:?} resolves to {}; Unicode encodings cannot be configured as legacy fallbacks",
                    encoding.name()
                ));
            }
            if !legacy_encodings
                .iter()
                .any(|candidate| std::ptr::eq(*candidate, encoding))
            {
                legacy_encodings.push(encoding);
            }
        }

        Ok(Self {
            legacy_encodings: legacy_encodings.into(),
        })
    }

    pub(crate) fn encoding_names(&self) -> Vec<&'static str> {
        self.legacy_encodings
            .iter()
            .map(|encoding| encoding.name())
            .collect()
    }

    pub fn read(&self, cue_path: &Path, strict: bool) -> Result<Cue> {
        Ok(self.decode(cue_path, strict)?.cue)
    }

    fn decode(&self, cue_path: &Path, strict: bool) -> Result<DecodedCue> {
        let bytes = fs::read(cue_path)
            .map_err(|err| anyhow!("failed to read cue file {}: {err}", cue_path.display()))?;
        let bytes = bytes.strip_prefix(UTF_8_BOM).unwrap_or(&bytes);

        match std::str::from_utf8(bytes) {
            Ok(decoded) => {
                let cue = parse_decoded_cue(decoded, strict).map_err(|err| {
                    anyhow!("failed to parse cue file {}: {err}", cue_path.display())
                })?;
                Ok(DecodedCue { cue, legacy: None })
            }
            Err(utf8_error) => self.decode_legacy(cue_path, strict, bytes, utf8_error),
        }
    }

    fn decode_legacy(
        &self,
        cue_path: &Path,
        strict: bool,
        bytes: &[u8],
        utf8_error: std::str::Utf8Error,
    ) -> Result<DecodedCue> {
        let cue_dir = cue_path
            .parent()
            .ok_or_else(|| anyhow!("cue file has no parent directory: {}", cue_path.display()))?;
        let mut failures = Vec::new();

        // ASCII FILE names resolve under every single-byte encoding, so the
        // configured order decides which one wins.
        for &encoding in self.legacy_encodings.as_ref() {
            let label = encoding.name();
            let (decoded, had_errors) = encoding.decode_without_bom_handling(bytes);
            if had_errors {
                failures.push(format!("{label}: decoding required replacement characters"));
                continue;
            }

            let cue = match parse_decoded_cue(&decoded, strict) {
                Ok(cue) => cue,
                Err(err) => {
                    failures.push(format!("{label}: parse failed: {err}"));
                    continue;
                }
            };

            if cue.files.is_empty() {
                failures.push(format!("{label}: parsed no FILE references"));
                continue;
            }

            let missing_files = missing_referenced_files(&cue, cue_dir);
            if !missing_files.is_empty() {
                failures.push(format!(
                    "{label}: referenced files do not exist: {}",
                    missing_files.join(", ")
                ));
                continue;
            }

            return Ok(DecodedCue {
                cue,
                legacy: Some(encoding),
            });
        }

        let failures = if failures.is_empty() {
            "no legacy encodings are configured".to_owned()
        } else {
            failures.join("; ")
        };
        Err(anyhow!(
            "failed to decode legacy cue file {}: input is not valid UTF-8 ({utf8_error}); no candidate decoding resolved all FILE references ({failures})",
            cue_path.display()
        ))
    }
}

#[cfg(test)]
impl Default for FilesystemCueReader {
    fn default() -> Self {
        Self::new(crate::bootstrap::settings::DEFAULT_LEGACY_ENCODING_LABELS)
            .expect("default CUE legacy encoding labels must be valid")
    }
}

impl CueSheetReader for FilesystemCueReader {
    async fn read_cue(&self, cue_path: &Path, parsing: CueParsing) -> Result<ParsedCue> {
        let decoded = self.decode(cue_path, parsing == CueParsing::Strict)?;
        if let Some(encoding) = decoded.legacy {
            eprintln!(
                "Decoded legacy CUE {} using {}",
                cue_path.display(),
                encoding.name()
            );
        }
        Ok(parsed_cue(decoded.cue))
    }
}

struct DecodedCue {
    cue: Cue,
    legacy: Option<&'static Encoding>,
}

fn parsed_cue(cue: Cue) -> ParsedCue {
    ParsedCue {
        title: cue.title,
        performer: cue.performer,
        files: cue
            .files
            .into_iter()
            .map(|file| ParsedCueFile {
                name: file.file,
                tracks: file.tracks.into_iter().map(parsed_track).collect(),
            })
            .collect(),
    }
}

fn parsed_track(track: Track) -> ParsedCueTrack {
    let index_01 = track
        .indices
        .iter()
        .find(|(index, _)| index == "01")
        .map(|(_, duration)| CdFrames::from_duration(*duration));
    ParsedCueTrack {
        is_audio: track.format.eq_ignore_ascii_case("AUDIO"),
        number: track.no,
        title: track.title,
        performer: track.performer,
        index_01,
    }
}

// rcue 0.1.3 adds whole seconds without overflow checks. Match its tokenization
// (including empty fields) and leave other syntax errors to its strict/lenient parser.
fn validate_timestamp_arithmetic(decoded: &str) -> Result<(), rcue::errors::CueError> {
    use rcue::util::next_token;

    for (index, line) in decoded.lines().enumerate() {
        let mut chars = line.trim().chars();
        match next_token(&mut chars).to_uppercase().as_str() {
            "INDEX" => {
                next_token(&mut chars);
            }
            "PREGAP" | "POSTGAP" => {}
            _ => continue,
        }
        let time = next_token(&mut chars);
        let mut parts = time.splitn(3, ':');
        let (Some(minutes), Some(seconds), Some(frames)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(minutes), Ok(seconds), Ok(frames)) = (
            minutes.parse::<u64>(),
            seconds.parse::<u64>(),
            frames.parse::<f64>(),
        ) else {
            continue;
        };
        let whole_seconds = (frames / 75.0).floor();
        if !whole_seconds.is_finite()
            || whole_seconds >= u64::MAX as f64
            || minutes
                .checked_mul(60)
                .and_then(|n| n.checked_add(seconds))
                .and_then(|n| n.checked_add(whole_seconds as u64))
                .is_none()
        {
            return Err(rcue::errors::CueError::Parse(format!(
                "timestamp overflow on line {}: {time}",
                index + 1
            )));
        }
    }
    Ok(())
}

fn parse_decoded_cue(
    decoded: &str,
    strict: bool,
) -> std::result::Result<Cue, rcue::errors::CueError> {
    validate_timestamp_arithmetic(decoded)?;
    let mut reader = Cursor::new(decoded.as_bytes());
    let mut cue = parse(&mut reader, strict)?;
    cue.files.dedup_by(|next, previous| {
        if next.file != previous.file {
            return false;
        }
        previous.tracks.append(&mut next.tracks);
        previous.comments.append(&mut next.comments);
        true
    });
    let mut seen = std::collections::HashSet::new();
    for file in &cue.files {
        if !seen.insert(&file.file) {
            return Err(rcue::errors::CueError::Parse(format!(
                "nonconsecutive FILE references to {}",
                file.file
            )));
        }
    }
    Ok(cue)
}

fn missing_referenced_files(cue: &Cue, cue_dir: &Path) -> Vec<String> {
    cue.files
        .iter()
        .map(|file| file.file.as_str())
        .filter(|file| !cue_dir.join(file).exists())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use anyhow::Result;
    use encoding_rs::WINDOWS_1252;
    use rcue::util::timestamp_to_duration;
    use tempfile::tempdir;

    use super::FilesystemCueReader;
    use crate::application::ports::{CueParsing, CueSheetReader};
    use crate::domain::{CdFrames, ParsedCue, ParsedCueFile, ParsedCueTrack};

    const WINDOWS_1252_CUE: &[u8] = b"TITLE \"Can\xE7\xE3o\"\n\
FILE \"can\xE7\xE3o.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    TITLE \"Faixa\"\n\
    INDEX 01 00:00:00\n";

    const WINDOWS_1251_CUE: &[u8] = b"REM DISCID 0A0B0C0D\n\
PERFORMER \"\xC0\xF0\xF2\xE8\xF1\xF2\"\n\
TITLE \"\xC0\xEB\xFC\xE1\xEE\xEC\"\n\
FILE \"\xE0\xEB\xFC\xE1\xEE\xEC.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    TITLE \"\xCF\xF0\xE8\xE2\xE5\xF2\"\n\
    INDEX 01 00:00:00\n\
  TRACK 02 AUDIO\n\
    TITLE \"\xCF\xEE\xEA\xE0\"\n\
    PERFORMER \"\xC3\xEE\xF1\xF2\xFC\"\n\
    INDEX 00 03:10:00\n\
    INDEX 01 03:12:37\n";

    const UTF_8_CUE: &str = "REM DISCID 0A0B0C0D\n\
PERFORMER \"Артист\"\n\
TITLE \"Альбом\"\n\
FILE \"альбом.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    TITLE \"Привет\"\n\
    INDEX 01 00:00:00\n\
  TRACK 02 AUDIO\n\
    TITLE \"Пока\"\n\
    PERFORMER \"Гость\"\n\
    INDEX 00 03:10:00\n\
    INDEX 01 03:12:37\n";

    async fn read(cue_path: &Path, parsing: CueParsing) -> Result<ParsedCue> {
        FilesystemCueReader::default()
            .read_cue(cue_path, parsing)
            .await
    }

    #[tokio::test]
    async fn rejects_timestamp_overflow_before_rcue_parses_indices_or_gaps() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("album.cue");
        for field in [
            "INDEX 01 307445734561825861:00:00",
            "pregap 307445734561825860:16:00",
            "POSTGAP 00:18446744073709551615:75",
            "INDEX  01:18446744073709551615:00",
        ] {
            fs::write(
                &path,
                format!("FILE \"album.wav\" WAVE\n  TRACK 01 AUDIO\n    {field}\n"),
            )
            .unwrap();
            for mode in [CueParsing::Lenient, CueParsing::Strict] {
                let error = read(&path, mode).await.unwrap_err();
                assert!(
                    error.to_string().contains("timestamp overflow"),
                    "{field}: {error}"
                );
            }
        }
    }

    #[tokio::test]
    async fn reads_a_utf_8_cue_into_the_domain_model() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        fs::write(&cue_path, UTF_8_CUE).unwrap();

        let cue = read(&cue_path, CueParsing::Strict).await.unwrap();

        assert_eq!(
            cue,
            ParsedCue {
                title: Some("Альбом".into()),
                performer: Some("Артист".into()),
                files: vec![ParsedCueFile {
                    name: "альбом.flac".into(),
                    tracks: vec![
                        ParsedCueTrack {
                            number: "01".into(),
                            title: Some("Привет".into()),
                            performer: None,
                            is_audio: true,
                            index_01: Some(CdFrames(0)),
                        },
                        ParsedCueTrack {
                            number: "02".into(),
                            title: Some("Пока".into()),
                            performer: Some("Гость".into()),
                            is_audio: true,
                            index_01: Some(CdFrames(192 * 75 + 37)),
                        },
                    ],
                }],
            }
        );
    }

    #[tokio::test]
    async fn legacy_windows_1251_cue_reads_into_the_same_model_as_its_utf_8_twin() {
        let tmp = tempdir().unwrap();
        let legacy_path = tmp.path().join("legacy.cue");
        let utf_8_path = tmp.path().join("utf8.cue");
        fs::write(&legacy_path, WINDOWS_1251_CUE).unwrap();
        fs::write(&utf_8_path, UTF_8_CUE).unwrap();
        fs::write(tmp.path().join("альбом.flac"), b"audio").unwrap();

        let legacy = read(&legacy_path, CueParsing::Strict).await.unwrap();
        let utf_8 = read(&utf_8_path, CueParsing::Strict).await.unwrap();

        assert_eq!(legacy, utf_8);
        assert_eq!(fs::read(&legacy_path).unwrap(), WINDOWS_1251_CUE);
    }

    #[tokio::test]
    async fn a_byte_order_mark_before_a_legacy_cue_leaves_its_first_line_intact() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("legacy.cue");
        let mut bytes = b"\xEF\xBB\xBF".to_vec();
        bytes.extend_from_slice(
            b"PERFORMER \"\xC0\xF0\xF2\xE8\xF1\xF2\"\n\
FILE \"\xE0\xEB\xFC\xE1\xEE\xEC.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    INDEX 01 00:00:00\n",
        );
        fs::write(&cue_path, bytes).unwrap();
        fs::write(tmp.path().join("альбом.flac"), b"audio").unwrap();

        let cue = read(&cue_path, CueParsing::Lenient).await.unwrap();

        assert_eq!(cue.performer.as_deref(), Some("Артист"));
        assert_eq!(cue.files[0].name, "альбом.flac");
    }

    #[tokio::test]
    async fn marks_non_audio_tracks_and_tracks_without_index_01() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        fs::write(
            &cue_path,
            "FILE \"album.wav\" WAVE\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n  TRACK 02 audio\n    INDEX 00 00:02:00\n",
        )
        .unwrap();

        let cue = read(&cue_path, CueParsing::Lenient).await.unwrap();

        let tracks = &cue.files[0].tracks;
        assert!(!tracks[0].is_audio);
        assert_eq!(tracks[0].index_01, Some(CdFrames(0)));
        assert!(tracks[1].is_audio);
        assert_eq!(tracks[1].index_01, None);
    }

    #[tokio::test]
    async fn keeps_every_file_of_a_multi_file_cue_in_order() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        fs::write(
            &cue_path,
            "FILE \"one.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\nFILE \"two.wav\" WAVE\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n  TRACK 03 AUDIO\n    INDEX 01 00:01:00\n",
        )
        .unwrap();

        let cue = read(&cue_path, CueParsing::Lenient).await.unwrap();

        assert_eq!(
            cue.files
                .iter()
                .map(|file| (file.name.as_str(), file.tracks.len()))
                .collect::<Vec<_>>(),
            [("one.wav", 1), ("two.wav", 2)]
        );
    }

    #[tokio::test]
    async fn merges_only_adjacent_references_to_the_same_file() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        let adjacent = r#"FILE "one.wav" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE "one.wav" WAVE
  TRACK 02 AUDIO
    INDEX 01 00:01:00
FILE "two.wav" WAVE
  TRACK 03 AUDIO
    INDEX 01 00:00:00
"#;
        fs::write(&cue_path, adjacent).unwrap();
        let cue = read(&cue_path, CueParsing::Lenient).await.unwrap();
        assert_eq!(cue.files.len(), 2);
        assert_eq!(cue.files[0].tracks[0].number, "01");
        assert_eq!(cue.files[0].tracks[1].number, "02");
        assert_eq!(cue.files[1].tracks[0].number, "03");

        let repeated = r#"FILE "one.wav" WAVE
  TRACK 04 AUDIO
    INDEX 01 00:02:00
"#;
        fs::write(&cue_path, format!("{adjacent}{repeated}")).unwrap();
        let err = read(&cue_path, CueParsing::Lenient).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("nonconsecutive FILE references to one.wav"));
    }

    #[tokio::test]
    async fn strict_parsing_rejects_what_lenient_parsing_reads() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        fs::write(
            &cue_path,
            "FILE \"album.wav\" WAVE\n  TRACK 01 AUDIO\n    BOGUS line\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let lenient = read(&cue_path, CueParsing::Lenient).await.unwrap();
        let err = read(&cue_path, CueParsing::Strict).await.unwrap_err();

        assert_eq!(lenient.files[0].tracks.len(), 1);
        assert!(
            err.to_string().contains("failed to parse cue file"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn missing_cue_file_is_an_error_naming_the_path() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("missing.cue");

        let err = read(&cue_path, CueParsing::Lenient).await.unwrap_err();

        assert!(err.to_string().contains("failed to read cue file"), "{err}");
        assert!(err.to_string().contains("missing.cue"), "{err}");
    }

    #[tokio::test]
    async fn errors_when_no_legacy_decoding_resolves_referenced_files() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("legacy.cue");
        fs::write(&cue_path, WINDOWS_1251_CUE).unwrap();

        let message = read(&cue_path, CueParsing::Strict)
            .await
            .unwrap_err()
            .to_string();

        assert!(message.contains("input is not valid UTF-8"), "{message}");
        assert!(
            message.contains("windows-1251: referenced files do not exist"),
            "{message}"
        );
        assert!(
            message.contains("windows-1250: referenced files do not exist"),
            "{message}"
        );
        assert_eq!(fs::read(&cue_path).unwrap(), WINDOWS_1251_CUE);
    }

    #[test]
    fn every_frame_of_a_cue_time_survives_rcues_float_conversion() {
        for (minutes, seconds) in [(0_u64, 0_u64), (3, 7), (79, 59)] {
            for frame in 0..CdFrames::PER_SECOND {
                let time = format!("{minutes:02}:{seconds:02}:{frame:02}");
                let duration = timestamp_to_duration(&time).expect("rcue parses a CUE time");

                assert_eq!(
                    CdFrames::from_duration(duration),
                    CdFrames((minutes * 60 + seconds) * CdFrames::PER_SECOND + frame),
                    "{time}"
                );
            }
        }
    }

    #[test]
    fn accepts_encoding_rs_labels_and_deduplicates_aliases() {
        let reader = FilesystemCueReader::new(["windows-1252", "cp1252"]).unwrap();

        assert_eq!(reader.legacy_encodings.as_ref(), [WINDOWS_1252]);
    }

    #[test]
    fn rejects_unsupported_encoding_label() {
        let err = FilesystemCueReader::new(["not-an-encoding"]).unwrap_err();

        assert!(err
            .to_string()
            .contains("unsupported CUE legacy encoding label: \"not-an-encoding\""));
    }

    #[test]
    fn rejects_unicode_encoding_as_legacy_fallback() {
        let err = FilesystemCueReader::new(["utf-8"]).unwrap_err();

        assert!(err
            .to_string()
            .contains("Unicode encodings cannot be configured as legacy fallbacks"));
    }

    #[test]
    fn reads_cue_with_configured_encoding_outside_defaults() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("western.cue");
        fs::write(&cue_path, WINDOWS_1252_CUE).unwrap();
        fs::write(tmp.path().join("canção.flac"), b"audio").unwrap();

        let default_error = FilesystemCueReader::default()
            .read(&cue_path, true)
            .unwrap_err();
        assert!(default_error
            .to_string()
            .contains("no candidate decoding resolved all FILE references"));

        let cue = FilesystemCueReader::new(["windows-1252"])
            .unwrap()
            .read(&cue_path, true)
            .unwrap();

        assert_eq!(cue.title.as_deref(), Some("Canção"));
        assert_eq!(cue.files[0].file, "canção.flac");
        assert_eq!(fs::read(&cue_path).unwrap(), WINDOWS_1252_CUE);
    }

    #[test]
    fn reports_when_legacy_fallbacks_are_disabled() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("western.cue");
        fs::write(&cue_path, WINDOWS_1252_CUE).unwrap();

        let err = FilesystemCueReader::new(std::iter::empty::<&str>())
            .unwrap()
            .read(&cue_path, true)
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("no legacy encodings are configured"));
    }

    #[test]
    fn uses_first_configured_encoding_when_ascii_file_resolves_under_several() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("CDImage.cue");
        fs::write(
            &cue_path,
            b"TITLE \"\xC0lbum\"\nFILE \"CDImage.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();
        fs::write(tmp.path().join("CDImage.flac"), b"audio").unwrap();

        let cyrillic_first = FilesystemCueReader::default()
            .read(&cue_path, true)
            .unwrap();
        let latin2_first = FilesystemCueReader::new(["windows-1250", "windows-1251"])
            .unwrap()
            .read(&cue_path, true)
            .unwrap();

        assert_eq!(cyrillic_first.title.as_deref(), Some("Аlbum"));
        assert_eq!(latin2_first.title.as_deref(), Some("Ŕlbum"));
    }
}
