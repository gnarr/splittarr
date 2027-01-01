use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::adapters::filesystem_cue_reader::FilesystemCueReader;
use crate::application::ports::{
    CueInputInspector, CueInputSnapshot, CueMetadataHint, CueReferencedAudioInput, CueTrackHint,
};

#[derive(Debug, Clone)]
pub struct FilesystemCueInputInspector {
    cue_reader: FilesystemCueReader,
}

impl FilesystemCueInputInspector {
    pub fn new(cue_reader: FilesystemCueReader) -> Self {
        Self { cue_reader }
    }
}

impl CueInputInspector for FilesystemCueInputInspector {
    async fn file_size(&self, path: &Path) -> Result<Option<i64>> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || file_size(&path))
            .await
            .map_err(|err| anyhow!("blocking task failed to join: {err}"))
    }

    async fn partial_identity(&self, path: &Path) -> Result<Option<String>> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let metadata = fs::symlink_metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            partial_identity(&path, &metadata)
        })
        .await
        .map_err(|err| anyhow!("blocking task failed to join: {err}"))
    }

    async fn is_same_file(&self, first: &Path, second: &Path) -> Result<bool> {
        let first = first.to_path_buf();
        let second = second.to_path_buf();
        tokio::task::spawn_blocking(move || is_same_file(&first, &second))
            .await
            .map_err(|err| anyhow!("blocking task failed to join: {err}"))
    }

    async fn snapshot_inputs(&self, cue_path: &Path) -> Result<CueInputSnapshot> {
        let cue_reader = self.cue_reader.clone();
        let cue_path = cue_path.to_path_buf();
        tokio::task::spawn_blocking(move || snapshot_inputs_sync(&cue_reader, &cue_path))
            .await
            .map_err(|err| anyhow!("blocking task failed to join: {err}"))?
    }

    async fn cue_metadata_hint(&self, cue_path: &Path) -> Result<CueMetadataHint> {
        let cue_reader = self.cue_reader.clone();
        let cue_path = cue_path.to_path_buf();
        tokio::task::spawn_blocking(move || cue_metadata_hint_sync(&cue_reader, &cue_path))
            .await
            .map_err(|err| anyhow!("blocking task failed to join: {err}"))
    }

    async fn cue_references_audio_file(&self, cue_path: &Path, audio_path: &Path) -> Result<bool> {
        let cue_reader = self.cue_reader.clone();
        let cue_path = cue_path.to_path_buf();
        let audio_path = audio_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            cue_references_audio_file_sync(&cue_reader, &cue_path, &audio_path)
        })
        .await
        .map_err(|err| anyhow!("blocking task failed to join: {err}"))
    }

    async fn filter_cue_files_for_audio(
        &self,
        cue_files: Vec<PathBuf>,
        audio_path: &Path,
    ) -> Result<Vec<PathBuf>> {
        let cue_reader = self.cue_reader.clone();
        let audio_path = audio_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            filter_cue_files_for_audio_sync(&cue_reader, cue_files, &audio_path)
        })
        .await
        .map_err(|err| anyhow!("blocking task failed to join: {err}"))
    }
}

fn snapshot_inputs_sync(
    cue_reader: &FilesystemCueReader,
    cue_path: &Path,
) -> Result<CueInputSnapshot> {
    let cue_size_bytes = file_size(cue_path);
    let cue = match cue_reader.read(cue_path, false) {
        Ok(cue) => cue,
        Err(err) => {
            eprintln!(
                "Unable to parse cue file for input snapshot {}: {err}",
                cue_path.display()
            );
            return Ok(CueInputSnapshot {
                content_fingerprint: None,
                cue_size_bytes,
                audio_inputs: Vec::new(),
            });
        }
    };
    let cue_dir = cue_path.parent().unwrap_or_else(|| Path::new("."));
    let audio_inputs = cue
        .files
        .iter()
        .map(|file| cue_dir.join(&file.file))
        .filter_map(existing_audio_input)
        .collect();

    let sources = cue
        .files
        .iter()
        .filter(|file| {
            file.tracks
                .iter()
                .any(|track| track.format.eq_ignore_ascii_case("AUDIO"))
        })
        .map(|file| content_digest(&cue_dir.join(&file.file)))
        .collect::<Option<Vec<_>>>();
    let content_fingerprint = content_digest(cue_path)
        .zip(sources)
        .map(|(cue, audio)| serde_json::to_string(&(cue, audio, cue_reader.encoding_names())))
        .transpose()?;

    Ok(CueInputSnapshot {
        content_fingerprint,
        cue_size_bytes,
        audio_inputs,
    })
}

fn cue_metadata_hint_sync(cue_reader: &FilesystemCueReader, cue_path: &Path) -> CueMetadataHint {
    let cue = cue_reader.read(cue_path, false).ok();
    let Some(cue) = cue else {
        return CueMetadataHint::empty(cue_path);
    };

    let tracks = cue
        .files
        .iter()
        .flat_map(|file| file.tracks.iter())
        .filter(|track| track.format.eq_ignore_ascii_case("AUDIO"))
        .map(|track| CueTrackHint {
            number: track.no.clone(),
            title: track.title.clone(),
            performer: track.performer.clone(),
        })
        .collect::<Vec<_>>();

    CueMetadataHint {
        path: cue_path.to_path_buf(),
        album_title: cue.title,
        performer: cue.performer,
        catalog: cue.catalog,
        disc_id: cue_comment_value(&cue.comments, "DISCID").map(str::to_owned),
        comments: cue.comments,
        track_count: tracks.len(),
        tracks,
    }
}

fn cue_comment_value<'a>(comments: &'a [(String, String)], key: &str) -> Option<&'a str> {
    comments
        .iter()
        .find(|(comment_key, _)| comment_key.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
}

fn cue_references_audio_file_sync(
    cue_reader: &FilesystemCueReader,
    cue_path: &Path,
    audio_path: &Path,
) -> bool {
    let cue = match cue_reader.read(cue_path, false) {
        Ok(cue) => cue,
        Err(err) => {
            eprintln!(
                "Unable to parse cue file while matching audio {}: {err}",
                cue_path.display()
            );
            return false;
        }
    };
    let cue_dir = cue_path.parent().unwrap_or_else(|| Path::new("."));

    cue.files
        .iter()
        .map(|file| cue_dir.join(&file.file))
        .any(|candidate| candidate == audio_path)
}

fn filter_cue_files_for_audio_sync(
    cue_reader: &FilesystemCueReader,
    cue_files: Vec<PathBuf>,
    audio_path: &Path,
) -> Vec<PathBuf> {
    cue_files
        .into_iter()
        .filter(|cue_path| cue_references_audio_file_sync(cue_reader, cue_path, audio_path))
        .collect()
}

fn existing_audio_input(path: PathBuf) -> Option<CueReferencedAudioInput> {
    let metadata = fs::metadata(&path).ok()?;
    Some(CueReferencedAudioInput {
        path,
        size_bytes: i64::try_from(metadata.len()).ok(),
    })
}

#[cfg(unix)]
pub(crate) fn partial_identity(_path: &Path, metadata: &fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    // Include change time to detect same-inode rewrites and inode reuse.
    Some(format!(
        "unix:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec()
    ))
}

#[cfg(not(unix))]
pub(crate) fn partial_identity(path: &Path, _metadata: &fs::Metadata) -> Option<String> {
    content_digest(path)
}

fn content_digest(path: &Path) -> Option<String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use sha1::{Digest, Sha1};
    use std::io::Read;

    if !path.is_file() {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut digest = Sha1::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).ok()?;
        if count == 0 {
            return Some(format!("sha1:{}", STANDARD.encode(digest.finalize())));
        }
        digest.update(&buffer[..count]);
    }
}

// One file under two names (a case-insensitive file system, a hard link) shares its device and inode.
pub(super) fn is_same_file(first: &Path, second: &Path) -> bool {
    let (Ok(first_metadata), Ok(second_metadata)) = (fs::metadata(first), fs::metadata(second))
    else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        first_metadata.dev() == second_metadata.dev()
            && first_metadata.ino() == second_metadata.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (first_metadata, second_metadata);
        matches!(
            (fs::canonicalize(first), fs::canonicalize(second)),
            (Ok(first), Ok(second)) if first == second
        )
    }
}

fn file_size(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .ok()
        .and_then(|metadata| i64::try_from(metadata.len()).ok())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::FilesystemCueInputInspector;
    use crate::adapters::filesystem_cue_reader::FilesystemCueReader;
    use crate::application::ports::{CueInputInspector, CueReferencedAudioInput};

    fn inspector() -> FilesystemCueInputInspector {
        FilesystemCueInputInspector::new(FilesystemCueReader::default())
    }

    #[tokio::test]
    async fn lidarr_hints_only_count_and_list_audio_tracks() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("mixed.cue");
        fs::write(
            &path,
            r#"FILE "mixed.wav" WAVE
  TRACK 01 MODE1/2352
    TITLE "Data"
    INDEX 01 00:00:00
  TRACK 02 audio
    TITLE "Music"
    INDEX 01 00:01:00
FILE "extras.bin" BINARY
  TRACK 03 MODE1/2352
    INDEX 01 00:00:00
"#,
        )
        .unwrap();

        let hint = inspector().cue_metadata_hint(&path).await.unwrap();
        assert_eq!(hint.track_count, 1);
        assert_eq!(hint.tracks.len(), 1);
        assert_eq!(hint.tracks[0].number, "02");
        assert_eq!(hint.tracks[0].title.as_deref(), Some("Music"));
    }

    #[tokio::test]
    async fn snapshot_inputs_returns_cue_size_and_existing_audio_inputs() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        let audio_path = tmp.path().join("album.flac");
        fs::write(
            &cue_path,
            "FILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();
        fs::write(&audio_path, b"audio").unwrap();

        let snapshot = inspector().snapshot_inputs(&cue_path).await.unwrap();

        assert!(snapshot.cue_size_bytes.is_some());
        assert_eq!(
            snapshot.audio_inputs,
            vec![CueReferencedAudioInput {
                path: audio_path,
                size_bytes: Some(5),
            }]
        );
    }

    #[tokio::test]
    async fn snapshot_inputs_skips_missing_referenced_audio() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        fs::write(
            &cue_path,
            "FILE \"missing.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let snapshot = inspector().snapshot_inputs(&cue_path).await.unwrap();

        assert!(snapshot.cue_size_bytes.is_some());
        assert!(snapshot.audio_inputs.is_empty());
    }

    #[tokio::test]
    async fn snapshot_inputs_returns_empty_audio_inputs_for_invalid_cue() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("broken.cue");
        fs::write(&cue_path, "not a cue").unwrap();

        let snapshot = inspector().snapshot_inputs(&cue_path).await.unwrap();

        assert!(snapshot.cue_size_bytes.is_some());
        assert!(snapshot.audio_inputs.is_empty());
    }

    #[tokio::test]
    async fn cue_matching_checks_exact_referenced_audio_file() {
        let tmp = tempdir().unwrap();
        let target_audio = tmp.path().join("target.flac");
        let other_audio = tmp.path().join("other.flac");
        let cue_path = tmp.path().join("target.cue");
        fs::write(&target_audio, b"audio").unwrap();
        fs::write(
            &cue_path,
            "FILE \"target.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let inspector = inspector();
        assert!(inspector
            .cue_references_audio_file(&cue_path, &target_audio)
            .await
            .unwrap());
        assert!(!inspector
            .cue_references_audio_file(&cue_path, &other_audio)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn invalid_cue_matching_returns_false() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("broken.cue");
        let audio_path = tmp.path().join("target.flac");
        fs::write(&cue_path, "not a cue").unwrap();

        let matches = inspector()
            .cue_references_audio_file(&cue_path, &audio_path)
            .await
            .unwrap();

        assert!(!matches);
    }
}
