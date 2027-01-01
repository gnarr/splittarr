use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::adapters::filesystem_cue_input_inspector::partial_identity;
use crate::application::ports::TrackCleanup;
use crate::domain::{CueSheet, GeneratedTrack, TrackCleanupOutcome, TrackCleanupStatus};

#[derive(Debug, Clone, Default)]
pub struct FilesystemTrackCleanup;

impl FilesystemTrackCleanup {
    pub fn new() -> Self {
        Self
    }
}

impl TrackCleanup for FilesystemTrackCleanup {
    async fn cleanup_tracks(&self, cues: &[CueSheet]) -> Result<Vec<TrackCleanupOutcome>> {
        let cues = cues.to_vec();
        tokio::task::spawn_blocking(move || cleanup_tracks(&cues))
            .await
            .map_err(|err| anyhow!("blocking task failed to join: {err}"))?
    }
}

fn cleanup_tracks(cues: &[CueSheet]) -> Result<Vec<TrackCleanupOutcome>> {
    let mut outcomes = Vec::new();

    for cue_sheet in cues {
        for track in &cue_sheet.tracks {
            let path = cleanup_track_path(cue_sheet, track);
            match remove_track(cue_sheet, track, &path) {
                Ok(()) => outcomes.push(TrackCleanupOutcome {
                    track_id: track.id.clone(),
                    status: TrackCleanupStatus::Deleted,
                    message: None,
                }),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    outcomes.push(TrackCleanupOutcome {
                        track_id: track.id.clone(),
                        status: TrackCleanupStatus::Missing,
                        message: Some(format!("{} was already absent", path.display())),
                    })
                }
                Err(err) => outcomes.push(TrackCleanupOutcome {
                    track_id: track.id.clone(),
                    status: TrackCleanupStatus::DeleteFailed,
                    message: Some(format!("{}: {err}", path.display())),
                }),
            }
        }
    }

    Ok(outcomes)
}

fn remove_track(cue: &CueSheet, track: &GeneratedTrack, path: &Path) -> std::io::Result<()> {
    let partial = path.extension().is_some_and(|ext| ext == "partial");
    if partial || track.partial_identity.is_some() {
        let position = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(".splittarr-"))
            .and_then(|name| name.strip_suffix(".partial"))
            .and_then(|number| number.parse::<usize>().ok());
        let metadata = fs::symlink_metadata(path)?;
        if track.cue_sheet_id != cue.id
            || track.download_id != cue.download_id
            || path.parent() != Path::new(&cue.path).parent()
            || (partial && position.unwrap_or_default() == 0)
            || !metadata.is_file()
            || track.size_bytes != i64::try_from(metadata.len()).ok()
            || track.partial_identity.is_none()
            || track.partial_identity != partial_identity(path, &metadata)
        {
            return Err(std::io::Error::other("not the recorded partial file"));
        }
    }
    fs::remove_file(path)
}

fn cleanup_track_path(cue_sheet: &CueSheet, track: &GeneratedTrack) -> PathBuf {
    let path = PathBuf::from(&track.path);
    if path.is_absolute() || path.parent() == Path::new(&cue_sheet.path).parent() {
        return path;
    }

    Path::new(&cue_sheet.path)
        .parent()
        .map_or(path.clone(), |cue_dir| cue_dir.join(path))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::domain::{CueSheet, CueSheetStatus, GeneratedTrack, TrackCleanupStatus};

    use super::{cleanup_track_path, cleanup_tracks};

    #[test]
    fn cleanup_resolves_legacy_relative_track_paths_from_cue_directory() {
        let cue_sheet = CueSheet {
            split_fingerprint: None,
            id: "cue-1".into(),
            download_id: "download-1".into(),
            path: "/downloads/album/album.cue".into(),
            status: CueSheetStatus::Split,
            message: None,
            updated_at: "2024-01-01 00:00:00".into(),
            tracks: Vec::new(),
        };
        let track = GeneratedTrack {
            partial_identity: None,
            is_pregap: false,
            id: "track-1".into(),
            cue_sheet_id: "cue-1".into(),
            download_id: "download-1".into(),
            path: "01 - Track.flac".into(),
            size_bytes: None,
            cleanup_status: TrackCleanupStatus::Pending,
            cleanup_message: None,
            deleted_at: None,
        };

        assert_eq!(
            cleanup_track_path(&cue_sheet, &track),
            PathBuf::from("/downloads/album/01 - Track.flac")
        );
    }

    #[test]
    fn cleanup_marks_missing_tracks_without_error() {
        let cues = [CueSheet {
            split_fingerprint: None,
            tracks: vec![GeneratedTrack {
                partial_identity: None,
                is_pregap: false,
                id: "track-1".into(),
                cue_sheet_id: "cue-1".into(),
                download_id: "download-1".into(),
                path: "/tmp/not-here.flac".into(),
                size_bytes: None,
                cleanup_status: TrackCleanupStatus::Pending,
                cleanup_message: None,
                deleted_at: None,
            }],
            id: "cue-1".into(),
            download_id: "download-1".into(),
            path: "/tmp/album.cue".into(),
            status: CueSheetStatus::Split,
            message: None,
            updated_at: String::new(),
        }];
        let outcomes = cleanup_tracks(&cues).unwrap();
        assert_eq!(outcomes[0].status, TrackCleanupStatus::Missing);
    }
}
