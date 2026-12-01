use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use anyhow::{anyhow, Result};
use regex::bytes::Regex;

use crate::application::ports::CueSplitter;
use crate::cue_file::CueReader;
use crate::domain::{SplitOutcome, SplitStatus};

#[derive(Debug, Clone)]
pub struct ShnsplitCueSplitter {
    cue_reader: CueReader,
    cue_strict: bool,
    shnsplit_path: PathBuf,
    overwrite: bool,
    format: String,
}

impl ShnsplitCueSplitter {
    pub fn new(
        cue_reader: CueReader,
        cue_strict: bool,
        shnsplit_path: PathBuf,
        overwrite: bool,
        format: String,
    ) -> Self {
        Self {
            cue_reader,
            cue_strict,
            shnsplit_path,
            overwrite,
            format,
        }
    }
}

impl CueSplitter for ShnsplitCueSplitter {
    async fn split_cue(&self, cue_path: &Path) -> Result<SplitOutcome> {
        let splitter = self.clone();
        let cue_path = cue_path.to_path_buf();
        tokio::task::spawn_blocking(move || splitter.split_cue_sync(&cue_path))
            .await
            .map_err(|err| anyhow!("blocking task failed to join: {err}"))?
    }
}

impl ShnsplitCueSplitter {
    fn split_cue_sync(&self, cue_path: &Path) -> Result<SplitOutcome> {
        let cue_dir = cue_path
            .parent()
            .ok_or_else(|| anyhow!("cue file has no parent directory: {}", cue_path.display()))?;
        let prepared_cue = self.cue_reader.prepare(cue_path, self.cue_strict)?;

        let expected_tracks = prepared_cue
            .cue
            .files
            .iter()
            .map(|file| file.tracks.len())
            .sum::<usize>();

        let referenced_files = prepared_cue
            .cue
            .files
            .iter()
            .map(|file| file.file.as_str())
            .filter(|file| cue_dir.join(file).exists())
            .collect::<BTreeSet<_>>();
        let referenced_paths = referenced_files
            .iter()
            .map(|file| cue_dir.join(file))
            .collect::<Vec<_>>();

        if referenced_files.is_empty() {
            return Ok(SplitOutcome {
                status: SplitStatus::Skipped,
                tracks: Vec::new(),
                message: Some("cue file does not reference an audio file in its directory".into()),
            });
        }

        let overwrite = if self.overwrite { "always" } else { "never" };
        let files_before = snapshot_audio_files(cue_dir)
            .inspect_err(|err| {
                eprintln!(
                    "Unable to snapshot audio files for {}: {err}",
                    cue_path.display()
                )
            })
            .ok();
        let output = {
            let mut command = Command::new(&self.shnsplit_path);
            command
                .current_dir(cue_dir)
                .arg("-f")
                .arg(&prepared_cue.command_path)
                .arg("-d")
                .arg(cue_dir)
                .arg("-t")
                .arg(&self.format)
                .args(decoder_args(&referenced_paths))
                .arg("-O")
                .arg(overwrite)
                .arg("-o")
                .arg("flac flac -s -8 -o %f -");

            for file in referenced_files {
                command.arg(file);
            }

            command.output().map_err(|err| {
                anyhow!("failed to run shnsplit for {}: {err}", cue_path.display())
            })?
        };

        let parsed_tracks = parse_generated_tracks(cue_dir, &output.stderr);
        let files_after = snapshot_audio_files_best_effort(cue_dir, cue_path);
        let no_files = BTreeSet::new();
        let detected_tracks = detect_generated_tracks(
            &referenced_paths,
            files_before.as_ref().unwrap_or(&no_files),
            &files_after,
        );
        let rejected = |message: String| {
            rejected_outcome(
                cue_dir,
                cue_path,
                &referenced_paths,
                files_before.as_ref(),
                message,
            )
        };

        if !output.status.success() {
            let status = output.status.code().map_or_else(
                || "terminated by signal".to_owned(),
                |code| code.to_string(),
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Ok(rejected(format!(
                "shnsplit failed for {} with status {status}: {stderr}",
                cue_path.display()
            )));
        }

        let tracks = select_generated_tracks(
            cue_path,
            expected_tracks,
            &referenced_paths,
            parsed_tracks,
            detected_tracks,
            &files_after,
        )
        .and_then(normalize_generated_track_filenames);
        match tracks {
            Ok(tracks) => Ok(SplitOutcome {
                status: SplitStatus::Split,
                tracks,
                message: None,
            }),
            Err(err) => Ok(rejected(err.to_string())),
        }
    }
}

fn rejected_outcome(
    cue_dir: &Path,
    cue_path: &Path,
    referenced_paths: &[PathBuf],
    files_before: Option<&BTreeSet<FileSnapshot>>,
    message: String,
) -> SplitOutcome {
    let Some(files_before) = files_before else {
        return SplitOutcome {
            status: SplitStatus::Failed,
            tracks: Vec::new(),
            message: Some(message),
        };
    };

    let files_now = snapshot_audio_files_best_effort(cue_dir, cue_path);
    let written = detect_generated_tracks(referenced_paths, files_before, &files_now);
    let (tracks, unnamed): (Vec<PathBuf>, Vec<PathBuf>) =
        normalize_rejected_track_filenames(written)
            .into_iter()
            .partition(|track| track.to_str().is_some());
    let message = if unnamed.is_empty() {
        message
    } else {
        let names = unnamed
            .iter()
            .map(|track| track.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{message}; left {} file(s) whose names cannot be recorded: {names}",
            unnamed.len()
        )
    };

    SplitOutcome {
        status: SplitStatus::Failed,
        tracks,
        message: Some(message),
    }
}

fn select_generated_tracks(
    cue_path: &Path,
    expected_tracks: usize,
    referenced_paths: &[PathBuf],
    parsed_tracks: Vec<PathBuf>,
    detected_tracks: Vec<PathBuf>,
    files_after: &BTreeSet<FileSnapshot>,
) -> Result<Vec<PathBuf>> {
    let parsed_existing = existing_unique_tracks(parsed_tracks);
    if parsed_existing.len() == expected_tracks {
        return Ok(parsed_existing);
    }

    let combined_tracks =
        existing_unique_tracks(parsed_existing.into_iter().chain(detected_tracks).collect());
    if combined_tracks.len() == expected_tracks {
        return Ok(combined_tracks);
    }

    let directory_tracks = non_source_audio_tracks(referenced_paths, files_after);
    if directory_tracks.len() == expected_tracks {
        return Ok(directory_tracks);
    }

    let generated_tracks = combined_tracks.len().max(directory_tracks.len());
    if generated_tracks == 0 {
        return Err(anyhow!(
            "shnsplit succeeded for {} but no generated tracks were detected",
            cue_path.display()
        ));
    }

    Err(anyhow!(
        "shnsplit generated {} track(s) for {} but cue contains {} track(s)",
        generated_tracks,
        cue_path.display(),
        expected_tracks
    ))
}

fn existing_unique_tracks(tracks: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = BTreeSet::new();
    tracks
        .into_iter()
        .filter(|track| track.exists())
        .filter(|track| unique.insert(track.clone()))
        .collect()
}

fn non_source_audio_tracks(
    referenced_paths: &[PathBuf],
    files_after: &BTreeSet<FileSnapshot>,
) -> Vec<PathBuf> {
    files_after
        .iter()
        .filter(|snapshot| !referenced_paths.iter().any(|path| path == &snapshot.path))
        .map(|snapshot| snapshot.path.clone())
        .collect()
}

fn parse_generated_tracks(cue_dir: &Path, stderr: &[u8]) -> Vec<PathBuf> {
    let re = Regex::new(
        r"Splitting \[(?P<input_file>[^]]+)] \((?P<input_length>[^)]+)\) --> \[(?P<output_file>[^]]+)] \((?P<output_length>[^)]+)\) :",
    )
    .expect("generated-track regex must compile");

    re.captures_iter(stderr)
        .filter_map(|cap| cap.name("output_file").map(|output| output.as_bytes()))
        .map(path_from_shnsplit_bytes)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                cue_dir.join(path)
            }
        })
        .collect()
}

fn path_from_shnsplit_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        PathBuf::from(OsString::from_vec(bytes.to_vec()))
    }

    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn normalize_generated_track_filenames(tracks: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let plan = build_generated_track_rename_plan(tracks)?;
    for rename in &plan {
        if rename.source != rename.target {
            fs::rename(&rename.source, &rename.target).map_err(|err| {
                anyhow!(
                    "failed to rename generated track {} to {}: {err}",
                    rename.source.display(),
                    rename.target.display()
                )
            })?;
        }
    }
    Ok(plan.into_iter().map(|rename| rename.target).collect())
}

fn normalize_rejected_track_filenames(tracks: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut normalized = Vec::with_capacity(tracks.len());
    for track in tracks {
        let target = match sanitized_generated_track_path(&track) {
            Ok(target) if target != track && !target.exists() => target,
            _ => {
                normalized.push(track);
                continue;
            }
        };
        match fs::rename(&track, &target) {
            Ok(()) => normalized.push(target),
            Err(err) => {
                eprintln!(
                    "Unable to rename rejected track {} to {}: {err}",
                    track.display(),
                    target.display()
                );
                normalized.push(track);
            }
        }
    }
    normalized
}

fn build_generated_track_rename_plan(tracks: Vec<PathBuf>) -> Result<Vec<GeneratedTrackRename>> {
    let mut plan = Vec::with_capacity(tracks.len());
    let mut targets = BTreeSet::new();

    for path in tracks {
        let target = sanitized_generated_track_path(&path)?;
        if !targets.insert(target.clone()) {
            return Err(anyhow!(
                "multiple generated tracks sanitize to the same path: {}",
                target.display()
            ));
        }
        if target.exists() && target != path {
            return Err(anyhow!(
                "sanitized generated track path already exists for {}: {}",
                path.display(),
                target.display()
            ));
        }
        plan.push(GeneratedTrackRename {
            source: path,
            target,
        });
    }

    Ok(plan)
}

fn sanitized_generated_track_path(path: &Path) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("generated track path has no file name: {}", path.display()))?;
    let sanitized = sanitize_file_name(file_name);
    if sanitized.is_empty() {
        return Err(anyhow!(
            "generated track filename sanitized to an empty name: {}",
            path.display()
        ));
    }

    Ok(path.with_file_name(sanitized))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GeneratedTrackRename {
    source: PathBuf,
    target: PathBuf,
}

fn sanitize_file_name(file_name: &std::ffi::OsStr) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        sanitize_file_name_bytes(file_name.as_bytes())
    }

    #[cfg(not(unix))]
    {
        sanitize_file_name_str(&file_name.to_string_lossy())
    }
}

#[cfg(unix)]
fn sanitize_file_name_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(value) => sanitize_file_name_str(value),
        Err(_) => sanitize_file_name_lossy_bytes(bytes),
    }
}

#[cfg(unix)]
fn sanitize_file_name_lossy_bytes(bytes: &[u8]) -> String {
    let mut sanitized = String::with_capacity(bytes.len());
    let mut previous_was_underscore = false;
    for byte in bytes {
        match ascii_replacement_for_byte(*byte) {
            ByteReplacement::Char(ch) => {
                sanitized.push(ch);
                previous_was_underscore = false;
            }
            ByteReplacement::Str(value) => {
                sanitized.push_str(value);
                previous_was_underscore = false;
            }
            ByteReplacement::Underscore => {
                push_collapsed_underscore(&mut sanitized, &mut previous_was_underscore)
            }
        }
    }
    trim_sanitized_file_name(sanitized)
}

fn sanitize_file_name_str(value: &str) -> String {
    let mut sanitized = String::with_capacity(value.len());
    let mut previous_was_underscore = false;
    for ch in value.chars() {
        match filename_replacement_for_char(ch) {
            CharReplacement::Char(ch) => {
                sanitized.push(ch);
                previous_was_underscore = false;
            }
            CharReplacement::Str(value) => {
                sanitized.push_str(value);
                previous_was_underscore = false;
            }
            CharReplacement::Underscore => {
                push_collapsed_underscore(&mut sanitized, &mut previous_was_underscore)
            }
        }
    }
    trim_sanitized_file_name(sanitized)
}

fn push_collapsed_underscore(value: &mut String, previous_was_underscore: &mut bool) {
    if !*previous_was_underscore {
        value.push('_');
        *previous_was_underscore = true;
    }
}

fn trim_sanitized_file_name(value: String) -> String {
    value.trim_matches(|ch| ch == ' ' || ch == '_').to_owned()
}

#[cfg(unix)]
enum ByteReplacement {
    Char(char),
    Str(&'static str),
    Underscore,
}

#[cfg(unix)]
fn ascii_replacement_for_byte(byte: u8) -> ByteReplacement {
    match byte {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b' ' | b'.' | b'-' | b'_' | b'\'' => {
            ByteReplacement::Char(char::from(byte))
        }
        0x91 | 0x92 => ByteReplacement::Char('\''),
        0x93 | 0x94 => ByteReplacement::Char('\''),
        0x96 | 0x97 => ByteReplacement::Char('-'),
        0x85 => ByteReplacement::Str("..."),
        _ => ByteReplacement::Underscore,
    }
}

enum CharReplacement {
    Char(char),
    Str(&'static str),
    Underscore,
}

fn filename_replacement_for_char(ch: char) -> CharReplacement {
    match ch {
        '\u{2018}' | '\u{2019}' => CharReplacement::Char('\''),
        '\u{201C}' | '\u{201D}' => CharReplacement::Char('\''),
        '\u{2013}' | '\u{2014}' => CharReplacement::Char('-'),
        '\u{2026}' => CharReplacement::Str("..."),
        '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => CharReplacement::Underscore,
        _ if ch.is_control() => CharReplacement::Underscore,
        _ => CharReplacement::Char(ch),
    }
}

fn decoder_args(referenced_paths: &[PathBuf]) -> Vec<&'static str> {
    if referenced_paths.is_empty() || !referenced_paths.iter().all(|path| is_flac_file(path)) {
        return Vec::new();
    }
    // shntool truncates the WAVE_FORMAT_EXTENSIBLE header flac writes above 16 bits; the encoder then rejects it.
    vec!["-i", "flac flac -cd -s --force-legacy-wave-format %f"]
}

fn detect_generated_tracks(
    referenced_paths: &[PathBuf],
    before: &BTreeSet<FileSnapshot>,
    after: &BTreeSet<FileSnapshot>,
) -> Vec<PathBuf> {
    after
        .iter()
        .filter(|snapshot| !referenced_paths.iter().any(|path| path == &snapshot.path))
        .filter(|snapshot| !before.contains(snapshot))
        .map(|snapshot| snapshot.path.clone())
        .collect()
}

fn snapshot_audio_files(root: &Path) -> Result<BTreeSet<FileSnapshot>> {
    let mut files = BTreeSet::new();
    for entry in fs::read_dir(root)
        .map_err(|err| anyhow!("failed to list cue directory {}: {err}", root.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() || !is_audio_file(&path) {
            continue;
        }

        let metadata = entry.metadata()?;
        files.insert(FileSnapshot {
            path,
            size: metadata.len(),
            modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        });
    }
    Ok(files)
}

fn snapshot_audio_files_best_effort(root: &Path, cue_path: &Path) -> BTreeSet<FileSnapshot> {
    match snapshot_audio_files(root) {
        Ok(files) => files,
        Err(err) => {
            eprintln!(
                "Unable to snapshot audio files for {}: {err}",
                cue_path.display()
            );
            BTreeSet::new()
        }
    }
}

fn is_flac_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("flac"))
}

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "flac" | "wav" | "ape" | "wv" | "m4a" | "mp3" | "ogg" | "opus" | "tta" | "aiff"
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FileSnapshot {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    #[cfg(all(unix, not(target_os = "macos")))]
    use std::ffi::OsString;
    #[cfg(all(unix, not(target_os = "macos")))]
    use std::os::unix::ffi::OsStringExt;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::{
        decoder_args, detect_generated_tracks, normalize_generated_track_filenames,
        parse_generated_tracks, rejected_outcome, sanitize_file_name_str,
        snapshot_audio_files_best_effort, ShnsplitCueSplitter,
    };
    use crate::cue_file::CueReader;
    use crate::domain::SplitStatus;

    #[test]
    fn splits_with_fake_shnsplit_and_records_absolute_tracks() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#": > "Artist - Album - 01 - Track One.flac"
echo "Splitting [album.flac] (0:01.00) --> [Artist - Album - 01 - Track One.flac] (0:01.00) :" >&2
exit 0
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Split);
        assert_eq!(
            result.tracks,
            vec![tmp.path().join("Artist - Album - 01 - Track One.flac")]
        );
    }

    #[test]
    fn skips_when_cue_references_no_existing_audio() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), false);
        let fake = write_fake_shnsplit(tmp.path(), "exit 1\n");
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Skipped);
        assert!(result.tracks.is_empty());
        assert!(result.message.unwrap().contains("does not reference"));
    }

    #[test]
    fn command_failure_rejects_the_split_with_the_files_it_wrote() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#": > "Artist - Album - 01 - Track One.flac"
echo "split failed" >&2
exit 2
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Failed);
        assert!(result.message.unwrap().contains("shnsplit failed"));
        assert_eq!(
            result.tracks,
            vec![tmp.path().join("Artist - Album - 01 - Track One.flac")]
        );
    }

    #[test]
    fn command_that_cannot_start_is_an_error() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let splitter = test_splitter(tmp.path().join("missing-shnsplit"));

        let err = splitter.split_cue_sync(&cue_path).unwrap_err();

        assert!(err.to_string().contains("failed to run shnsplit"));
    }

    #[test]
    fn splits_windows_1251_cue_via_temporary_utf8_copy() {
        assert_legacy_cue_split(WINDOWS_1251_CUE, "альбом.flac", "TITLE \"Альбом\"");
    }

    #[test]
    fn splits_windows_1250_cue_via_temporary_utf8_copy() {
        assert_legacy_cue_split(WINDOWS_1250_CUE, "żółć.flac", "TITLE \"Żółć\"");
    }

    #[test]
    fn splits_cue_with_configured_encoding_outside_defaults() {
        assert_legacy_cue_split_with_reader(
            CueReader::new(["windows-1252"]).unwrap(),
            WINDOWS_1252_CUE,
            "canção.flac",
            "TITLE \"Canção\"",
        );
    }

    #[test]
    fn removes_temporary_utf8_cue_when_shnsplit_fails() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("legacy.cue");
        fs::write(&cue_path, WINDOWS_1251_CUE).unwrap();
        fs::write(tmp.path().join("альбом.flac"), b"audio").unwrap();
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#"cue_file=
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-f" ]; then
    cue_file=$2
    break
  fi
  shift
done
printf '%s' "$cue_file" > cue-argument.log
while IFS= read -r line || [ -n "$line" ]; do
  printf '%s\n' "$line"
done < "$cue_file" > cue-content.log
echo "split failed" >&2
exit 2
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Failed);
        assert!(result.message.unwrap().contains("shnsplit failed"));
        let temporary_cue = fs::read_to_string(tmp.path().join("cue-argument.log")).unwrap();
        assert!(!Path::new(&temporary_cue).exists());
        assert_eq!(fs::read(&cue_path).unwrap(), WINDOWS_1251_CUE);
    }

    #[test]
    fn errors_when_no_legacy_decoding_resolves_referenced_files() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("legacy.cue");
        fs::write(&cue_path, WINDOWS_1251_CUE).unwrap();
        let fake = write_fake_shnsplit(tmp.path(), ": > shnsplit-was-invoked\nexit 1\n");
        let splitter = test_splitter(fake);

        let err = splitter.split_cue_sync(&cue_path).unwrap_err();
        let message = err.to_string();

        assert!(message.contains("input is not valid UTF-8"));
        assert!(message.contains("no candidate decoding resolved all FILE references"));
        assert!(message.contains("windows-1251: referenced files do not exist"));
        assert!(message.contains("windows-1250: referenced files do not exist"));
        assert!(!tmp.path().join("shnsplit-was-invoked").exists());
        assert_eq!(fs::read(&cue_path).unwrap(), WINDOWS_1251_CUE);
    }

    #[test]
    fn parses_generated_tracks_relative_to_cue_directory() {
        let tmp = tempdir().unwrap();
        let stderr = "Splitting [album.flac] (0:01.00) --> [01 - Track.flac] (0:01.00) :";

        let tracks = parse_generated_tracks(tmp.path(), stderr.as_bytes());

        assert_eq!(tracks, vec![tmp.path().join("01 - Track.flac")]);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn splitter_sanitizes_non_utf8_track_paths_from_stderr() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#"name=$(printf 'Artist - Album - 01 - You\222re Lost.flac')
printf 'track' > "$name"
printf 'Splitting [album.flac] (0:01.00) --> [%s] (0:01.00) :\n' "$name" >&2
exit 0
"#,
        );
        let splitter = test_splitter(fake);
        let raw_path = tmp.path().join(PathBuf::from(OsString::from_vec(
            b"Artist - Album - 01 - You\x92re Lost.flac".to_vec(),
        )));
        let expected = tmp.path().join("Artist - Album - 01 - You're Lost.flac");

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Split);
        assert_eq!(result.tracks, vec![expected]);
        assert!(result.tracks[0].exists());
        assert!(!raw_path.exists());
    }

    #[test]
    fn splitter_preserves_unicode_track_filename() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let track_name = "Тестовий Виконавець - Тестова Збірка - 01 - Вигадана Пісня.flac";
        let fake = write_fake_shnsplit(
            tmp.path(),
            &format!(
                ": > \"{track_name}\"\nprintf 'Splitting [album.flac] (0:01.00) --> [{track_name}] (0:01.00) :\\n' >&2\nexit 0\n"
            ),
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Split);
        assert_eq!(result.tracks, vec![tmp.path().join(track_name)]);
        assert!(result.tracks[0].exists());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn splitter_reconciles_directory_tracks_when_detection_misses_non_utf8_names() {
        let tmp = tempdir().unwrap();
        let cue_path = write_ten_track_fixture_album(tmp.path());
        let raw_tracks = [
            b"Artist - Album - 02 - You\x92re Lost.flac".to_vec(),
            b"Artist - Album - 09 - I Can\x92t See.flac".to_vec(),
            b"Artist - Album - 10 - Music\x92s Over.flac".to_vec(),
        ];
        let raw_paths = raw_tracks
            .iter()
            .map(|name| {
                tmp.path()
                    .join(PathBuf::from(OsString::from_vec(name.clone())))
            })
            .collect::<Vec<_>>();
        for path in &raw_paths {
            fs::write(path, b"track").unwrap();
        }
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#"for n in 01 03 04 05 06 07 08; do
  track="Artist - Album - $n - Track $n.flac"
  printf 'track' > "$track"
  printf 'Splitting [album.flac] (0:01.00) --> [%s] (0:01.00) :\n' "$track" >&2
done
exit 0
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Split);
        assert_eq!(result.tracks.len(), 10);
        assert_eq!(
            result.tracks,
            vec![
                tmp.path().join("Artist - Album - 01 - Track 01.flac"),
                tmp.path().join("Artist - Album - 02 - You're Lost.flac"),
                tmp.path().join("Artist - Album - 03 - Track 03.flac"),
                tmp.path().join("Artist - Album - 04 - Track 04.flac"),
                tmp.path().join("Artist - Album - 05 - Track 05.flac"),
                tmp.path().join("Artist - Album - 06 - Track 06.flac"),
                tmp.path().join("Artist - Album - 07 - Track 07.flac"),
                tmp.path().join("Artist - Album - 08 - Track 08.flac"),
                tmp.path().join("Artist - Album - 09 - I Can't See.flac"),
                tmp.path().join("Artist - Album - 10 - Music's Over.flac"),
            ]
        );
        for track in &result.tracks {
            assert!(track.exists());
        }
        for path in &raw_paths {
            assert!(!path.exists());
        }
    }

    #[test]
    fn normalizes_unicode_punctuation_and_preserves_unicode_letters() {
        let sanitized = sanitize_file_name_str(
            "Artist - Album - 02 - \u{201C}Café\u{201D}\u{2014}déjà vu\u{2026}.flac",
        );

        assert_eq!(sanitized, "Artist - Album - 02 - 'Café'-déjà vu....flac");
    }

    #[cfg(unix)]
    #[test]
    fn sanitizes_windows_1252_curly_double_quotes_consistently() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let sanitized = super::sanitize_file_name(OsStr::from_bytes(
            b"Artist - Album - 02 - \x93Cafe\x94.flac",
        ));

        assert_eq!(sanitized, "Artist - Album - 02 - 'Cafe'.flac");
    }

    #[test]
    fn sanitizer_collapses_underscores_and_trims_edges() {
        let sanitized = sanitize_file_name_str("  :* Track ?.flac  ");

        assert_eq!(sanitized, "Track _.flac");
    }

    #[test]
    fn generated_track_rename_preflight_rejects_duplicate_sanitized_targets() {
        let tmp = tempdir().unwrap();
        let first = tmp.path().join("Artist - Album - 01 - caf\u{2018}.flac");
        let second = tmp.path().join("Artist - Album - 01 - caf\u{2019}.flac");
        let target = tmp.path().join("Artist - Album - 01 - caf'.flac");
        fs::write(&first, "first").unwrap();
        fs::write(&second, "second").unwrap();

        let err =
            normalize_generated_track_filenames(vec![first.clone(), second.clone()]).unwrap_err();

        assert!(err
            .to_string()
            .contains("multiple generated tracks sanitize to the same path"));
        assert!(first.exists());
        assert!(second.exists());
        assert!(!target.exists());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn splitter_fails_when_sanitized_track_path_collides() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        fs::write(
            tmp.path().join("Artist - Album - 01 - You're Lost.flac"),
            "existing",
        )
        .unwrap();
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#"name=$(printf 'Artist - Album - 01 - You\222re Lost.flac')
printf 'track' > "$name"
printf 'Splitting [album.flac] (0:01.00) --> [%s] (0:01.00) :\n' "$name" >&2
exit 0
"#,
        );
        let splitter = test_splitter(fake);
        let existing = tmp.path().join("Artist - Album - 01 - You're Lost.flac");
        let raw_path = tmp.path().join(PathBuf::from(OsString::from_vec(
            b"Artist - Album - 01 - You\x92re Lost.flac".to_vec(),
        )));

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Failed);
        assert!(result.tracks.is_empty());
        let message = result.message.unwrap();
        assert!(message.contains("sanitized generated track path already exists"));
        assert!(message.contains("left 1 file(s) whose names cannot be recorded"));
        assert_eq!(fs::read(&existing).unwrap(), b"existing");
        assert!(raw_path.exists());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn rejected_split_records_a_non_utf8_output_under_its_sanitized_name() {
        let tmp = tempdir().unwrap();
        let cue_path = write_two_track_fixture_album(tmp.path());
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#"name=$(printf 'Artist - Album - 01 - You\222re Lost.flac')
printf 'track' > "$name"
printf 'Splitting [album.flac] (0:01.00) --> [%s] (0:01.00) :\n' "$name" >&2
exit 0
"#,
        );
        let splitter = test_splitter(fake);
        let raw_path = tmp.path().join(PathBuf::from(OsString::from_vec(
            b"Artist - Album - 01 - You\x92re Lost.flac".to_vec(),
        )));

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Failed);
        assert!(result.message.unwrap().contains("cue contains 2 track(s)"));
        assert_eq!(
            result.tracks,
            vec![tmp.path().join("Artist - Album - 01 - You're Lost.flac")]
        );
        assert!(!raw_path.exists());
    }

    #[test]
    fn rejected_record_includes_files_renamed_before_the_failure() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let input = tmp.path().join("album.flac");
        let before = super::snapshot_audio_files(tmp.path()).unwrap();
        let renamed = tmp.path().join("Artist - Album - 01 - Track One.flac");
        fs::write(&renamed, b"track").unwrap();

        let result = rejected_outcome(
            tmp.path(),
            &cue_path,
            &[input],
            Some(&before),
            "failed to rename generated track".into(),
        );

        assert_eq!(result.status, SplitStatus::Failed);
        assert_eq!(result.tracks, vec![renamed]);
    }

    #[test]
    fn falls_back_to_filesystem_detection_when_stderr_has_no_track_lines() {
        let tmp = tempdir().unwrap();
        let input = tmp.path().join("album.flac");
        let output = tmp.path().join("01 - Track.flac");
        fs::write(&input, b"input").unwrap();
        let before = super::snapshot_audio_files(tmp.path()).unwrap();
        fs::write(&output, b"track").unwrap();
        let after = super::snapshot_audio_files(tmp.path()).unwrap();

        let tracks = detect_generated_tracks(&[input], &before, &after);

        assert_eq!(tracks, vec![output]);
    }

    #[test]
    fn uses_explicit_flac_decoder_for_flac_inputs() {
        let args = decoder_args(&[PathBuf::from("album.flac")]);

        assert_eq!(
            args,
            vec!["-i", "flac flac -cd -s --force-legacy-wave-format %f"]
        );
    }

    #[test]
    fn splitter_detects_tracks_without_matching_stderr() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#": > "Artist - Album - 01 - Track One.flac"
echo "split complete" >&2
exit 0
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Split);
        assert_eq!(
            result.tracks,
            vec![tmp.path().join("Artist - Album - 01 - Track One.flac")]
        );
    }

    #[test]
    fn splitter_rejects_partial_generated_track_detection() {
        let tmp = tempdir().unwrap();
        let cue_path = write_two_track_fixture_album(tmp.path());
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#": > "Artist - Album - 01 - Track One.flac"
echo "split complete" >&2
exit 0
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Failed);
        let message = result.message.unwrap();
        assert!(message.contains("shnsplit generated 1 track(s)"));
        assert!(message.contains("cue contains 2 track(s)"));
        assert_eq!(
            result.tracks,
            vec![tmp.path().join("Artist - Album - 01 - Track One.flac")]
        );
    }

    #[test]
    fn rejected_split_never_claims_a_reported_file_it_did_not_write() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let existing = tmp.path().join("Artist - Album - 01 - Track One.flac");
        fs::write(&existing, b"already here").unwrap();
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#"echo "Splitting [album.flac] (0:01.00) --> [Artist - Album - 01 - Track One.flac] (0:01.00) :" >&2
echo "refusing to overwrite" >&2
exit 2
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Failed);
        assert!(result.tracks.is_empty());
        assert_eq!(fs::read(&existing).unwrap(), b"already here");
    }

    #[test]
    fn rejected_split_claims_nothing_without_a_snapshot_from_before_it() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let input = tmp.path().join("album.flac");
        fs::write(tmp.path().join("bonus.flac"), b"torrent audio").unwrap();
        fs::write(
            tmp.path().join("Artist - Album - 01 - Track One.flac"),
            b"track",
        )
        .unwrap();

        let result = rejected_outcome(
            tmp.path(),
            &cue_path,
            &[input],
            None,
            "shnsplit failed".into(),
        );

        assert_eq!(result.status, SplitStatus::Failed);
        assert!(result.tracks.is_empty());
    }

    #[test]
    fn rejected_split_never_claims_audio_that_was_already_there() {
        let tmp = tempdir().unwrap();
        let cue_path = write_two_track_fixture_album(tmp.path());
        fs::write(tmp.path().join("bonus.flac"), b"torrent audio").unwrap();
        fs::write(tmp.path().join("extra.flac"), b"torrent audio").unwrap();
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#": > "Artist - Album - 01 - Track One.flac"
echo "split complete" >&2
exit 0
"#,
        );
        let splitter = test_splitter(fake);

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Failed);
        assert_eq!(
            result.tracks,
            vec![tmp.path().join("Artist - Album - 01 - Track One.flac")]
        );
    }

    #[test]
    fn splitter_passes_flac_decoder_argument() {
        let tmp = tempdir().unwrap();
        let cue_path = write_fixture_album(tmp.path(), true);
        let args_log = tmp.path().join("args.log");
        let fake = write_fake_shnsplit(
            tmp.path(),
            &format!(
                "printf '%s\\n' \"$@\" > \"{}\"\n: > \"Artist - Album - 01 - Track One.flac\"\necho \"Splitting [album.flac] (0:01.00) --> [Artist - Album - 01 - Track One.flac] (0:01.00) :\" >&2\nexit 0\n",
                args_log.display()
            ),
        );
        let splitter = test_splitter(fake);

        splitter.split_cue_sync(&cue_path).unwrap();
        let args = fs::read_to_string(args_log).unwrap();
        let args = args.lines().collect::<Vec<_>>();

        let decoder_index = args.iter().position(|arg| *arg == "-i").unwrap() + 1;
        assert_eq!(
            args[decoder_index],
            "flac flac -cd -s --force-legacy-wave-format %f"
        );
        let cue_arg_index = args.iter().position(|arg| *arg == "-f").unwrap() + 1;
        assert_eq!(args[cue_arg_index], "album.cue");
    }

    #[test]
    fn best_effort_snapshot_failure_does_not_block_stderr_track_detection() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        let missing_dir = tmp.path().join("missing");

        let files = snapshot_audio_files_best_effort(&missing_dir, &cue_path);

        assert!(files.is_empty());
    }

    fn test_splitter(shnsplit_path: PathBuf) -> ShnsplitCueSplitter {
        ShnsplitCueSplitter::new(
            CueReader::default(),
            true,
            shnsplit_path,
            true,
            "%p - %a - %n - %t".into(),
        )
    }

    fn assert_legacy_cue_split(fixture: &[u8], audio_file_name: &str, decoded_title: &str) {
        assert_legacy_cue_split_with_reader(
            CueReader::default(),
            fixture,
            audio_file_name,
            decoded_title,
        );
    }

    fn assert_legacy_cue_split_with_reader(
        cue_reader: CueReader,
        fixture: &[u8],
        audio_file_name: &str,
        decoded_title: &str,
    ) {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("legacy.cue");
        fs::write(&cue_path, fixture).unwrap();
        fs::write(tmp.path().join(audio_file_name), b"audio").unwrap();
        let fake = write_fake_shnsplit(
            tmp.path(),
            r#"cue_file=
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-f" ]; then
    cue_file=$2
    break
  fi
  shift
done
printf '%s' "$cue_file" > cue-argument.log
while IFS= read -r line || [ -n "$line" ]; do
  printf '%s\n' "$line"
done < "$cue_file" > cue-content.log
: > "Artist - Album - 01 - Track One.flac"
echo "Splitting [input.flac] (0:01.00) --> [Artist - Album - 01 - Track One.flac] (0:01.00) :" >&2
exit 0
"#,
        );
        let splitter =
            ShnsplitCueSplitter::new(cue_reader, true, fake, true, "%p - %a - %n - %t".into());

        let result = splitter.split_cue_sync(&cue_path).unwrap();

        assert_eq!(result.status, SplitStatus::Split);
        assert_eq!(
            result.tracks,
            vec![tmp.path().join("Artist - Album - 01 - Track One.flac")]
        );
        assert_eq!(fs::read(&cue_path).unwrap(), fixture);
        let temporary_cue =
            PathBuf::from(fs::read_to_string(tmp.path().join("cue-argument.log")).unwrap());
        assert!(temporary_cue.is_absolute());
        assert!(!temporary_cue.starts_with(tmp.path()));
        assert!(!temporary_cue.exists());
        let temporary_contents = fs::read_to_string(tmp.path().join("cue-content.log")).unwrap();
        assert!(temporary_contents.contains(decoded_title));
        assert!(temporary_contents.contains(&format!("FILE \"{audio_file_name}\" WAVE")));
    }

    fn write_fixture_album(dir: &Path, with_audio: bool) -> PathBuf {
        let cue_path = dir.join("album.cue");
        fs::write(
            &cue_path,
            r#"PERFORMER "Artist"
TITLE "Album"
FILE "album.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Track One"
    PERFORMER "Artist"
    INDEX 01 00:00:00
"#,
        )
        .unwrap();
        if with_audio {
            fs::write(dir.join("album.flac"), "").unwrap();
        }
        cue_path
    }

    fn write_two_track_fixture_album(dir: &Path) -> PathBuf {
        let cue_path = dir.join("album.cue");
        fs::write(
            &cue_path,
            r#"PERFORMER "Artist"
TITLE "Album"
FILE "album.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Track One"
    PERFORMER "Artist"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Track Two"
    PERFORMER "Artist"
    INDEX 01 01:00:00
"#,
        )
        .unwrap();
        fs::write(dir.join("album.flac"), "").unwrap();
        cue_path
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn write_ten_track_fixture_album(dir: &Path) -> PathBuf {
        let cue_path = dir.join("album.cue");
        let mut cue = String::from(
            r#"PERFORMER "Artist"
TITLE "Album"
FILE "album.flac" WAVE
"#,
        );
        for track in 1..=10 {
            cue.push_str(&format!(
                r#"  TRACK {track:02} AUDIO
    TITLE "Track {track:02}"
    PERFORMER "Artist"
    INDEX 01 {track:02}:00:00
"#
            ));
        }
        fs::write(&cue_path, cue).unwrap();
        fs::write(dir.join("album.flac"), "").unwrap();
        cue_path
    }

    fn write_fake_shnsplit(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-shnsplit");
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    const WINDOWS_1251_CUE: &[u8] = b"PERFORMER \"\xC0\xF0\xF2\xE8\xF1\xF2\"\n\
TITLE \"\xC0\xEB\xFC\xE1\xEE\xEC\"\n\
FILE \"\xE0\xEB\xFC\xE1\xEE\xEC.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    TITLE \"\xCF\xF0\xE8\xE2\xE5\xF2\"\n\
    PERFORMER \"\xC0\xF0\xF2\xE8\xF1\xF2\"\n\
    INDEX 01 00:00:00\n";

    const WINDOWS_1250_CUE: &[u8] = b"PERFORMER \"\xA3ukasz\"\n\
TITLE \"\xAF\xF3\xB3\xE6\"\n\
FILE \"\xBF\xF3\xB3\xE6.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    TITLE \"Track One\"\n\
    PERFORMER \"\xA3ukasz\"\n\
    INDEX 01 00:00:00\n";

    const WINDOWS_1252_CUE: &[u8] = b"PERFORMER \"Artista\"\n\
TITLE \"Can\xE7\xE3o\"\n\
FILE \"can\xE7\xE3o.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    TITLE \"Faixa\"\n\
    PERFORMER \"Artista\"\n\
    INDEX 01 00:00:00\n";
}
