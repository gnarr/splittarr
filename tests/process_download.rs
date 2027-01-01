//! Runs whole monitor cycles over real files and states what each kind of split outcome does to a download.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use tempfile::{tempdir, TempDir};

use splittarr::adapters::filesystem_cleanup::FilesystemTrackCleanup;
use splittarr::adapters::filesystem_cue_input_inspector::FilesystemCueInputInspector;
use splittarr::adapters::filesystem_cue_reader::FilesystemCueReader;
use splittarr::adapters::filesystem_cue_scanner::FilesystemCueScanner;
use splittarr::adapters::filesystem_download_log::FilesystemDownloadLog;
use splittarr::adapters::sqlite_download_store::SqliteDownloadStore;
use splittarr::application::ports::{
    CueSplitter, DownloadStore, ManualImportRequest, ManualImportResult, ManualImportTrigger,
    QueueSource,
};
use splittarr::application::service::{MonitorService, ProcessingAdapters};
use splittarr::application::split_cue_image::ExistingTracks;
use splittarr::domain::{
    CueSheetStatus, DownloadLifecycleState, FailedImportCandidate, Pregap, QueueSnapshot,
    SplitOutcome, TrackCleanupStatus, TrackedDownload,
};

use crate::common::audio::{write_file, Audio, AudioFormat, WavHeader};
use crate::common::cue_sheet::{CueFile, CueSheet, CueTrack};
use crate::common::splitter::{build_splitter, SplitterSettings};
use crate::common::tracks::{assert_tracks, entries, ExpectedTrack};

const DOWNLOAD_ID: &str = "download-1";

/// Lidarr's queue: the download is listed as a failed import until `leave_queue` is called.
struct Queue {
    album_dir: PathBuf,
    listed: Cell<bool>,
}

impl QueueSource for &Queue {
    async fn queue_snapshot(&self) -> Result<QueueSnapshot> {
        Ok(if self.listed.get() {
            QueueSnapshot {
                total_records: 1,
                pages_fetched: 1,
                active_download_ids: HashSet::from([DOWNLOAD_ID.to_owned()]),
                failed_imports: vec![FailedImportCandidate {
                    download_id: DOWNLOAD_ID.to_owned(),
                    title: "Album".to_owned(),
                    status: "completed".to_owned(),
                    output_path: self.album_dir.to_string_lossy().into_owned(),
                    tracked_download_state: "importFailed".to_owned(),
                }],
            }
        } else {
            QueueSnapshot {
                total_records: 0,
                pages_fetched: 1,
                active_download_ids: HashSet::new(),
                failed_imports: Vec::new(),
            }
        })
    }
}

#[derive(Default)]
struct ManualImports {
    requests: RefCell<Vec<ManualImportRequest>>,
}

impl ManualImportTrigger for &ManualImports {
    async fn trigger_manual_import(
        &self,
        request: ManualImportRequest,
    ) -> Result<ManualImportResult> {
        self.requests.borrow_mut().push(request);
        Ok(ManualImportResult::Disabled)
    }
}

/// The splitter under test, counting its runs so a test can tell a re-split from a recorded result.
struct CountingSplitter {
    settings: SplitterSettings,
    runs: Cell<usize>,
}

impl CueSplitter for &CountingSplitter {
    fn settings_key(&self) -> Option<String> {
        build_splitter(&self.settings).unwrap().settings_key()
    }

    async fn split_cue(
        &self,
        cue_path: &Path,
        inputs: &[PathBuf],
        published: &[PathBuf],
    ) -> Result<SplitOutcome> {
        self.runs.set(self.runs.get() + 1);
        build_splitter(&self.settings)?
            .split_cue(cue_path, inputs, published)
            .await
    }
}

struct Monitor {
    _root: TempDir,
    album_dir: PathBuf,
    store: SqliteDownloadStore,
    splitter: CountingSplitter,
    manual_imports: ManualImports,
}

impl Monitor {
    fn new() -> Self {
        let root = tempdir().expect("a temporary directory can be created");
        let album_dir = root.path().join("Artist - Album");
        std::fs::create_dir(&album_dir).expect("the album directory can be created");
        let store =
            SqliteDownloadStore::open(root.path().join("data")).expect("the download store opens");
        Self {
            _root: root,
            album_dir,
            store,
            splitter: CountingSplitter {
                settings: SplitterSettings::default(),
                runs: Cell::new(0),
            },
            manual_imports: ManualImports::default(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.album_dir.join(name)
    }

    /// Runs one monitor cycle per entry: `true` while Lidarr still lists the download.
    async fn run_cycles(&self, listed: &[bool]) {
        let queue = Queue {
            album_dir: self.album_dir.clone(),
            listed: Cell::new(true),
        };
        let cue_reader = FilesystemCueReader::new(&self.splitter.settings.legacy_encodings)
            .expect("the default labels are valid");
        let service = MonitorService::new(
            &queue,
            self.store.clone(),
            ProcessingAdapters {
                cue_scanner: FilesystemCueScanner::new(),
                cue_input_inspector: FilesystemCueInputInspector::new(cue_reader),
                cue_splitter: &self.splitter,
                manual_import: &self.manual_imports,
                download_log: FilesystemDownloadLog::new(true),
                track_cleanup: FilesystemTrackCleanup::new(),
            },
            60,
        );
        for listed in listed {
            queue.listed.set(*listed);
            service.run_once().await.expect("a monitor cycle runs");
        }
    }

    async fn download(&self) -> TrackedDownload {
        self.store
            .get_tracked_download(DOWNLOAD_ID)
            .await
            .expect("the store answers")
            .expect("the download is tracked")
    }

    fn track_paths(download: &TrackedDownload) -> Vec<PathBuf> {
        download
            .cue_sheets
            .iter()
            .flat_map(|cue_sheet| &cue_sheet.tracks)
            .map(|track| PathBuf::from(&track.path))
            .collect()
    }
}

fn album(monitor: &Monitor, first_index: u64) {
    Audio::noise(AudioFormat::CD, 450, 1).write_flac(&monitor.path("Album.flac"));
    CueSheet::album(vec![CueFile::wave(
        "Album.flac",
        vec![
            CueTrack::audio("One", first_index),
            CueTrack::audio("Two", 167),
            CueTrack::audio("Three", 301),
        ],
    )])
    .write(&monitor.path("Album.cue"));
}

#[tokio::test]
async fn a_split_album_is_handed_to_manual_import_and_cleaned_up_once_it_leaves_the_queue() {
    let monitor = Monitor::new();
    album(&monitor, 0);
    let tracks = [
        monitor.path("Artist - Album - 01 - One.flac"),
        monitor.path("Artist - Album - 02 - Two.flac"),
        monitor.path("Artist - Album - 03 - Three.flac"),
    ];

    monitor.run_cycles(&[true, true]).await;

    let download = monitor.download().await;
    assert_eq!(
        download.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(download.last_error, None);
    assert_eq!(download.cue_sheets.len(), 1);
    assert_eq!(download.cue_sheets[0].status, CueSheetStatus::Split);
    assert_eq!(Monitor::track_paths(&download), tracks);
    assert_eq!(
        monitor.splitter.runs.get(),
        1,
        "a download awaiting import is not split again"
    );
    let offered: Vec<Vec<PathBuf>> = monitor
        .manual_imports
        .requests
        .borrow()
        .iter()
        .map(|request| request.generated_tracks.clone())
        .collect();
    assert_eq!(
        offered,
        [tracks.to_vec()],
        "a download awaiting import is not processed again"
    );

    monitor.run_cycles(&[false]).await;

    let download = monitor.download().await;
    assert_eq!(download.lifecycle_state, DownloadLifecycleState::Completed);
    assert!(
        download
            .cue_sheets
            .iter()
            .flat_map(|cue_sheet| &cue_sheet.tracks)
            .all(|track| track.cleanup_status == TrackCleanupStatus::Deleted),
        "{download:?}"
    );
    assert!(tracks.iter().all(|track| !track.exists()));
    assert_eq!(entries(&monitor.album_dir), ["Album.cue", "Album.flac"]);
}

#[tokio::test]
async fn a_track_cannot_overwrite_a_later_cues_source_or_its_alias() {
    let monitor = Monitor::new();
    album(&monitor, 0);
    let source = monitor.path("Artist - Album - 02 - Two.flac");
    Audio::noise(AudioFormat::CD, 75, 3).write_flac(&source);
    let alias = monitor.path("Artist - Album - 01 - One.flac");
    std::fs::hard_link(&source, &alias).unwrap();
    let original = std::fs::read(&source).unwrap();
    CueSheet::album(vec![CueFile::wave(
        "Artist - Album - 02 - Two.flac",
        vec![CueTrack::audio("Other", 0)],
    )])
    .write(&monitor.path("Other.cue"));

    monitor.run_cycles(&[true]).await;
    assert!(std::fs::read(&alias).unwrap() == original);
    assert!(std::fs::read(&source).unwrap() == original);
    assert_eq!(
        monitor.download().await.lifecycle_state,
        DownloadLifecycleState::Failed
    );
    assert!(!monitor.path("Artist - Album - 03 - Three.flac").exists());
    std::fs::remove_file(&alias).unwrap();
    monitor.run_cycles(&[true, false]).await;
    assert!(std::fs::read(&source).unwrap() == original);
    assert!(!alias.exists());
}

fn write_two_tracks(monitor: &Monitor, boundary: u64) {
    CueSheet::album(vec![CueFile::wave(
        "Album.wav",
        vec![CueTrack::audio("One", 0), CueTrack::audio("Two", boundary)],
    )])
    .write(&monitor.path("Album.cue"));
}

async fn interrupted_split() -> (Monitor, PathBuf) {
    let monitor = Monitor::new();
    Audio::noise(AudioFormat::CD, 60, 1).write_wav(&monitor.path("Album.wav"), WavHeader::Pcm);
    write_two_tracks(&monitor, 20);
    let conflict = monitor.path("Artist - Album - 02 - Two.flac");
    std::fs::create_dir(&conflict).unwrap();
    monitor.run_cycles(&[true]).await;
    assert_eq!(
        monitor.download().await.cue_sheets[0].status,
        CueSheetStatus::Incomplete
    );
    std::fs::remove_dir(conflict).unwrap();
    let first = monitor.path("Artist - Album - 01 - One.flac");
    (monitor, first)
}

fn assert_imported_audio(monitor: &Monitor, audio: &Audio, boundary: u64) {
    assert_tracks(
        &monitor.album_dir,
        &monitor.manual_imports.requests.borrow()[0].generated_tracks,
        &[
            ExpectedTrack::new("Artist - Album - 01 - One.flac", audio, 0..boundary),
            ExpectedTrack::to_end("Artist - Album - 02 - Two.flac", audio, boundary),
        ],
    );
}

#[tokio::test]
async fn a_stale_publication_does_not_make_a_failed_retry_terminal() {
    let (monitor, first) = interrupted_split().await;
    std::fs::remove_file(&first).unwrap();
    std::fs::create_dir(&first).unwrap();
    monitor.run_cycles(&[true]).await;
    assert!(monitor.manual_imports.requests.borrow().is_empty());

    std::fs::remove_dir(first).unwrap();
    monitor.run_cycles(&[true]).await;
    assert_imported_audio(&monitor, &Audio::noise(AudioFormat::CD, 60, 1), 20);
}

#[tokio::test]
async fn an_interrupted_split_marks_only_the_published_pregap() {
    let mut monitor = Monitor::new();
    monitor.splitter.settings.pregap = Pregap::Keep;
    album(&monitor, 33);
    std::fs::create_dir(monitor.path("Artist - Album - 01 - One.flac")).unwrap();
    monitor.run_cycles(&[true]).await;

    let download = monitor.download().await;
    let cue = &download.cue_sheets[0];
    assert_eq!(cue.status, CueSheetStatus::Incomplete);
    let pregap = monitor.path("Artist - Album - 00 - pregap.flac");
    assert!(pregap.is_file());
    for track in &cue.tracks {
        assert_eq!(track.is_pregap, Path::new(&track.path) == pregap);
    }
}

#[tokio::test]
async fn same_size_source_edit_invalidates_published_audio() {
    let (monitor, _) = interrupted_split().await;
    let replacement = Audio::noise(AudioFormat::CD, 60, 2);
    replacement.write_wav(&monitor.path("Album.wav"), WavHeader::Pcm);
    monitor.run_cycles(&[true]).await;
    assert_imported_audio(&monitor, &replacement, 20);
}

#[tokio::test]
async fn changed_cue_boundary_invalidates_published_audio() {
    let (monitor, _) = interrupted_split().await;
    write_two_tracks(&monitor, 30);
    monitor.run_cycles(&[true]).await;
    assert_imported_audio(&monitor, &Audio::noise(AudioFormat::CD, 60, 1), 30);
}

#[tokio::test]
async fn changed_settings_with_the_same_names_respect_no_overwrite() {
    let (mut monitor, first) = interrupted_split().await;
    let previous = std::fs::read(&first).unwrap();
    monitor.splitter.settings.existing_tracks = ExistingTracks::Keep;
    monitor.run_cycles(&[true, true]).await;
    let blocked = monitor.download().await;
    assert_eq!(blocked.cue_sheets[0].status, CueSheetStatus::TracksExist);
    assert!(Monitor::track_paths(&blocked).is_empty());
    assert!(monitor.manual_imports.requests.borrow().is_empty());
    assert!(std::fs::read(first).unwrap() == previous);
}

#[tokio::test]
async fn resuming_a_completed_cue_after_removing_a_track_replaces_the_import_list() {
    let (monitor, _) = interrupted_split().await;
    monitor.run_cycles(&[true]).await;
    monitor
        .store
        .mark_download_processing(DOWNLOAD_ID)
        .await
        .unwrap();
    CueSheet::album(vec![CueFile::wave(
        "Album.wav",
        vec![CueTrack::audio("One", 0)],
    )])
    .write(&monitor.path("Album.cue"));
    monitor.run_cycles(&[true]).await;
    let paths = Monitor::track_paths(&monitor.download().await);
    assert_eq!(
        monitor.manual_imports.requests.borrow()[1].generated_tracks,
        paths
    );
    assert_tracks(
        &monitor.album_dir,
        &paths,
        &[ExpectedTrack::to_end(
            "Artist - Album - 01 - One.flac",
            &Audio::noise(AudioFormat::CD, 60, 1),
            0,
        )],
    );
}

#[tokio::test]
async fn renamed_tracks_replace_records_without_claiming_old_paths() {
    let (mut monitor, first) = interrupted_split().await;
    write_file(&first, b"unrelated replacement");
    monitor.splitter.settings.naming = "%n - %t".into();
    monitor.run_cycles(&[true]).await;
    let expected = vec![monitor.path("01 - One.flac"), monitor.path("02 - Two.flac")];
    assert_eq!(Monitor::track_paths(&monitor.download().await), expected);
    assert_eq!(
        monitor.manual_imports.requests.borrow()[0].generated_tracks,
        expected
    );
    monitor.run_cycles(&[false]).await;
    assert_eq!(std::fs::read(first).unwrap(), b"unrelated replacement");
    assert!(expected.iter().all(|path| !path.exists()));
}

#[cfg(unix)]
#[tokio::test]
async fn a_late_conflict_on_the_second_track_can_recover_after_restart() {
    let mut monitor = Monitor::new();
    monitor.splitter.settings.existing_tracks = ExistingTracks::Keep;
    album(&monitor, 0);
    let conflict = monitor.path("Artist - Album - 02 - Two.flac");
    let missing = monitor.path("missing.flac");
    // A dangling link passes the metadata check but blocks atomic publication.
    std::os::unix::fs::symlink(&missing, &conflict).unwrap();
    monitor.run_cycles(&[true]).await;
    let failed = monitor.download().await;
    assert_eq!(failed.lifecycle_state, DownloadLifecycleState::Failed);
    assert_eq!(failed.cue_sheets[0].status, CueSheetStatus::Incomplete);
    assert_eq!(std::fs::read_link(&conflict).unwrap(), missing);
    assert!(monitor.manual_imports.requests.borrow().is_empty());

    use std::os::unix::fs::MetadataExt;
    let first = monitor.path("Artist - Album - 01 - One.flac");
    let inode = std::fs::metadata(&first).unwrap().ino();
    // Simulate the state left by older versions after publishing only track 01.
    monitor
        .store
        .record_cue_result(&failed.cue_sheets[0], CueSheetStatus::Failed, None, &[])
        .await
        .unwrap();
    monitor
        .store
        .mark_download_awaiting_import(DOWNLOAD_ID)
        .await
        .unwrap();
    monitor.store = SqliteDownloadStore::open(monitor._root.path().join("data")).unwrap();
    std::fs::remove_file(&conflict).unwrap();
    write_file(&conflict, b"still occupied");
    monitor.run_cycles(&[true]).await;
    let blocked = monitor.download().await;
    assert_eq!(blocked.lifecycle_state, DownloadLifecycleState::Failed);
    assert_eq!(blocked.cue_sheets[0].status, CueSheetStatus::Incomplete);
    assert_eq!(Monitor::track_paths(&blocked), std::slice::from_ref(&first));
    assert_eq!(std::fs::read(&conflict).unwrap(), b"still occupied");
    assert!(monitor.manual_imports.requests.borrow().is_empty());

    monitor.store = SqliteDownloadStore::open(monitor._root.path().join("data")).unwrap();
    std::fs::remove_file(conflict).unwrap();
    monitor.run_cycles(&[true]).await;
    assert_eq!(std::fs::metadata(&first).unwrap().ino(), inode);
    let recovered = monitor.download().await;
    assert_eq!(
        recovered.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(recovered.last_error, None);
    assert_eq!(monitor.splitter.runs.get(), 3);
    assert_eq!(
        monitor.manual_imports.requests.borrow()[0]
            .generated_tracks
            .len(),
        3
    );
    assert_eq!(Monitor::track_paths(&recovered).len(), 3);
}

#[tokio::test]
async fn consecutive_failures_reuse_partial_names_and_replace_only_this_cues_records() {
    let monitor = Monitor::new();
    album(&monitor, 0);
    let source = monitor.path("Album.flac");
    let whole = std::fs::read(&source).unwrap();
    std::fs::write(&source, &whole[..whole.len() * 2 / 3]).unwrap();
    let unrelated = monitor.path(".splittarr-1.partial");
    let published = monitor.path("Existing.flac");
    write_file(&unrelated, b"untracked");
    write_file(&published, b"published");

    monitor.run_cycles(&[true]).await;
    let first = monitor.download().await;
    let paths = Monitor::track_paths(&first);
    assert_eq!(paths.len(), 2);
    std::fs::remove_file(&paths[0]).unwrap();

    monitor.run_cycles(&[true]).await;
    let second = monitor.download().await;
    assert_eq!(monitor.splitter.runs.get(), 2);
    assert_eq!(second.lifecycle_state, DownloadLifecycleState::Failed);
    assert_eq!(Monitor::track_paths(&second), paths);
    assert!(paths.iter().all(|path| path.is_file()));
    for track in &second.cue_sheets[0].tracks {
        assert!(first.cue_sheets[0]
            .tracks
            .iter()
            .all(|old| old.id != track.id));
    }
    assert!(monitor.manual_imports.requests.borrow().is_empty());

    std::fs::write(&source, whole).unwrap();
    monitor.run_cycles(&[true]).await;
    let recovered = monitor.download().await;
    assert_eq!(
        recovered.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(Monitor::track_paths(&recovered).len(), 3);
    assert!(paths.iter().all(|path| !path.exists()));
    assert_eq!(std::fs::read(unrelated).unwrap(), b"untracked");
    assert_eq!(std::fs::read(published).unwrap(), b"published");
}

#[tokio::test]
async fn changed_partial_blocks_retry_but_removed_siblings_are_forgotten() {
    let monitor = Monitor::new();
    album(&monitor, 0);
    let source = monitor.path("Album.flac");
    let whole = std::fs::read(&source).unwrap();
    std::fs::write(&source, &whole[..whole.len() * 2 / 3]).unwrap();
    monitor.run_cycles(&[true]).await;
    let paths = Monitor::track_paths(&monitor.download().await);
    std::fs::write(&paths[0], b"replacement").unwrap();

    monitor.run_cycles(&[true]).await;
    let failed = monitor.download().await;
    assert_eq!(failed.lifecycle_state, DownloadLifecycleState::Failed);
    assert_eq!(monitor.splitter.runs.get(), 1);
    assert_eq!(Monitor::track_paths(&failed), paths[..1]);
    assert!(failed
        .last_error
        .unwrap()
        .contains("not the recorded partial"));
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"replacement");
    assert!(!paths[1].exists());
}

#[tokio::test]
async fn equal_length_replacement_survives_retry_and_queue_cleanup_after_restart() {
    let mut monitor = Monitor::new();
    album(&monitor, 0);
    let source = monitor.path("Album.flac");
    let whole = std::fs::read(&source).unwrap();
    std::fs::write(&source, &whole[..whole.len() * 2 / 3]).unwrap();
    monitor.run_cycles(&[true]).await;

    let partial = Monitor::track_paths(&monitor.download().await).remove(0);
    let replacement = vec![0x55; std::fs::read(&partial).unwrap().len()];
    std::fs::rename(&partial, monitor.path("original")).unwrap();
    write_file(&partial, &replacement);
    monitor.store = SqliteDownloadStore::open(monitor._root.path().join("data")).unwrap();

    monitor.run_cycles(&[true, false]).await;
    let failed = monitor.download().await;
    assert_eq!(monitor.splitter.runs.get(), 1);
    assert_eq!(failed.lifecycle_state, DownloadLifecycleState::Failed);
    assert_eq!(
        failed.cue_sheets[0].tracks[0].cleanup_status,
        TrackCleanupStatus::DeleteFailed
    );
    assert_eq!(std::fs::read(partial).unwrap(), replacement);
}

#[tokio::test]
async fn partial_files_allow_retry_and_are_only_used_for_cleanup() {
    let mut monitor = Monitor::new();
    album(&monitor, 0);
    let image = monitor.path("Album.flac");
    let whole = std::fs::read(&image).unwrap();
    std::fs::write(&image, &whole[..whole.len() * 2 / 3]).unwrap();

    monitor.run_cycles(&[true]).await;
    let failed = monitor.download().await;
    assert_eq!(failed.lifecycle_state, DownloadLifecycleState::Failed);
    let partials = Monitor::track_paths(&failed);
    assert!(!partials.is_empty());
    assert!(partials
        .iter()
        .all(|path| path.extension().unwrap() == "partial"));
    assert!(monitor.manual_imports.requests.borrow().is_empty());

    // Simulate a download left awaiting import by the previous splitter.
    monitor
        .store
        .mark_download_awaiting_import(DOWNLOAD_ID)
        .await
        .unwrap();
    monitor.store = SqliteDownloadStore::open(monitor._root.path().join("data")).unwrap();
    std::fs::write(&image, whole).unwrap();
    monitor.run_cycles(&[true]).await;
    assert_eq!(monitor.splitter.runs.get(), 2);
    assert_eq!(
        monitor.download().await.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );

    // Resume after recording the successful split but before triggering import.
    monitor
        .store
        .mark_download_processing(DOWNLOAD_ID)
        .await
        .unwrap();
    monitor.run_cycles(&[true]).await;
    assert_eq!(monitor.splitter.runs.get(), 2);
    monitor.run_cycles(&[false]).await;
    let imports = monitor.manual_imports.requests.borrow();
    assert_eq!(imports.len(), 2);
    for request in imports.iter() {
        assert_eq!(request.generated_tracks.len(), 3);
        assert!(request
            .generated_tracks
            .iter()
            .all(|path| path.extension().unwrap() == "flac"));
    }
    assert!(partials.iter().all(|path| !path.exists()));
}

#[tokio::test]
async fn a_corrupt_image_fails_the_download_and_is_retried() {
    let monitor = Monitor::new();
    let mut image = b"fLaC".to_vec();
    image.resize(64 * 1024, 0x55);
    write_file(&monitor.path("Album.flac"), &image);
    CueSheet::album(vec![CueFile::wave(
        "Album.flac",
        vec![CueTrack::audio("One", 0), CueTrack::audio("Two", 167)],
    )])
    .write(&monitor.path("Album.cue"));

    monitor.run_cycles(&[true, true]).await;

    let download = monitor.download().await;
    assert_eq!(download.lifecycle_state, DownloadLifecycleState::Failed);
    assert!(Monitor::track_paths(&download).is_empty());
    assert_eq!(
        monitor.splitter.runs.get(),
        2,
        "a failed cue is tried again"
    );
    assert!(monitor.manual_imports.requests.borrow().is_empty());
}

#[tokio::test]
async fn a_cue_without_its_audio_is_skipped_and_the_download_awaits_import() {
    let monitor = Monitor::new();
    CueSheet::album(vec![CueFile::wave(
        "Album.flac",
        vec![CueTrack::audio("One", 0), CueTrack::audio("Two", 167)],
    )])
    .write(&monitor.path("Album.cue"));

    monitor.run_cycles(&[true]).await;

    let download = monitor.download().await;
    assert_eq!(
        download.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(download.cue_sheets[0].status, CueSheetStatus::Skipped);
    assert_eq!(download.last_error, None);
    assert!(Monitor::track_paths(&download).is_empty());
    assert!(monitor.manual_imports.requests.borrow().is_empty());
}

#[tokio::test]
async fn removing_a_conflict_allows_import_after_restart() {
    let mut monitor = Monitor::new();
    monitor.splitter.settings.existing_tracks = ExistingTracks::Keep;
    album(&monitor, 0);
    let existing = monitor.path("Artist - Album - 02 - Two.flac");
    write_file(&existing, b"kept");

    monitor.run_cycles(&[true]).await;

    let download = monitor.download().await;
    assert_eq!(download.lifecycle_state, DownloadLifecycleState::Failed);
    assert_eq!(download.cue_sheets[0].status, CueSheetStatus::TracksExist);
    assert_eq!(
        download.last_error,
        Some(format!(
            "{}: track file(s) already exist and overwriting is off: {}",
            monitor.path("Album.cue").display(),
            existing.display()
        ))
    );
    assert!(monitor.manual_imports.requests.borrow().is_empty());
    assert_eq!(
        std::fs::read(&existing).expect("the existing track is readable"),
        b"kept"
    );

    // Recover downloads parked by the previous version as well.
    monitor
        .store
        .mark_download_awaiting_import(DOWNLOAD_ID)
        .await
        .unwrap();
    monitor.store = SqliteDownloadStore::open(monitor._root.path().join("data")).unwrap();
    std::fs::remove_file(existing).unwrap();
    monitor.run_cycles(&[true]).await;
    let recovered = monitor.download().await;
    assert_eq!(
        recovered.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(recovered.last_error, None);
    assert_eq!(monitor.manual_imports.requests.borrow().len(), 1);
}

#[tokio::test]
async fn existing_track_warning_survives_retrying_another_cue() {
    let mut monitor = Monitor::new();
    monitor.splitter.settings.existing_tracks = ExistingTracks::Keep;
    album(&monitor, 0);
    let existing = monitor.path("Artist - Album - 02 - Two.flac");
    write_file(&existing, b"kept");
    write_file(&monitor.path("Other.flac"), b"invalid");
    CueSheet::album(vec![CueFile::wave(
        "Other.flac",
        vec![CueTrack::audio("Other", 0)],
    )])
    .write(&monitor.path("Other.cue"));

    monitor.run_cycles(&[true]).await;
    assert_eq!(
        monitor.download().await.lifecycle_state,
        DownloadLifecycleState::Failed
    );

    std::fs::copy(monitor.path("Album.flac"), monitor.path("Other.flac")).unwrap();
    monitor.run_cycles(&[true]).await;
    let download = monitor.download().await;
    assert_eq!(download.lifecycle_state, DownloadLifecycleState::Failed);
    assert!(download
        .last_error
        .unwrap()
        .contains(&existing.display().to_string()));
    assert_eq!(monitor.splitter.runs.get(), 4);
    assert!(monitor.manual_imports.requests.borrow().is_empty());

    monitor.splitter.settings.existing_tracks = ExistingTracks::Overwrite;
    monitor.run_cycles(&[true]).await;
    let recovered = monitor.download().await;
    assert_eq!(
        recovered.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(recovered.last_error, None);
    assert_eq!(monitor.splitter.runs.get(), 6);
    assert_eq!(
        monitor.manual_imports.requests.borrow()[0]
            .generated_tracks
            .len(),
        4
    );
}

#[tokio::test]
async fn a_cue_without_tracks_beside_an_album_does_not_hold_back_its_import() {
    let monitor = Monitor::new();
    album(&monitor, 0);
    write_file(&monitor.path("notes.cue"), b"REM just a note\n");

    monitor.run_cycles(&[true]).await;

    let download = monitor.download().await;
    assert_eq!(
        download.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(download.last_error, None);
    let offered: Vec<usize> = monitor
        .manual_imports
        .requests
        .borrow()
        .iter()
        .map(|request| request.generated_tracks.len())
        .collect();
    assert_eq!(offered, [3], "the three tracks of the album are offered");
}

#[tokio::test]
async fn the_download_log_records_the_split() {
    let monitor = Monitor::new();
    album(&monitor, 0);

    monitor.run_cycles(&[true]).await;

    let log = std::fs::read_to_string(monitor.path("splittarr.log"))
        .expect("the download log is written next to the album");
    for line in [
        "Split status: Split; generated 3 track(s)",
        "Final processing state: awaiting_import",
        "Generated tracks total: 3",
    ] {
        assert!(log.contains(line), "the log must contain {line:?}:\n{log}");
    }
}

#[tokio::test]
async fn an_album_with_kept_hidden_audio_is_split_with_track_00_and_handed_to_manual_import() {
    let mut monitor = Monitor::new();
    monitor.splitter.settings.pregap = Pregap::Keep;
    album(&monitor, 33);
    let tracks = [
        monitor.path("Artist - Album - 00 - pregap.flac"),
        monitor.path("Artist - Album - 01 - One.flac"),
        monitor.path("Artist - Album - 02 - Two.flac"),
        monitor.path("Artist - Album - 03 - Three.flac"),
    ];

    monitor.run_cycles(&[true]).await;

    let download = monitor.download().await;
    assert_eq!(
        download.lifecycle_state,
        DownloadLifecycleState::AwaitingImport
    );
    assert_eq!(download.last_error, None);
    assert_eq!(download.cue_sheets[0].status, CueSheetStatus::Split);
    assert_eq!(Monitor::track_paths(&download), tracks);
    let offered: Vec<Vec<PathBuf>> = monitor
        .manual_imports
        .requests
        .borrow()
        .iter()
        .map(|request| request.generated_tracks.clone())
        .collect();
    assert!(download.cue_sheets[0].tracks[0].is_pregap);
    assert!(download.cue_sheets[0].tracks[1..]
        .iter()
        .all(|track| !track.is_pregap));
    assert_eq!(
        monitor.manual_imports.requests.borrow()[0].pregaps,
        [tracks[0].clone()]
    );
    assert_eq!(offered, [tracks.to_vec()]);
}

mod pending {
    use std::path::PathBuf;

    use splittarr::domain::{CueSheetStatus, DownloadLifecycleState};

    use crate::common::audio::{Audio, AudioFormat};
    use crate::common::cue_sheet::{CueFile, CueSheet, CueTrack};

    use super::Monitor;

    #[tokio::test]
    #[ignore = "pending: the in-process splitter cuts AIFF into AIFF"]
    async fn an_aiff_album_is_split_into_aiff_and_handed_to_manual_import() {
        let monitor = Monitor::new();
        Audio::noise(AudioFormat::CD, 450, 2).write_aiff(&monitor.path("Album.aiff"));
        CueSheet::album(vec![CueFile::wave(
            "Album.aiff",
            vec![CueTrack::audio("One", 0), CueTrack::audio("Two", 167)],
        )])
        .write(&monitor.path("Album.cue"));
        let tracks = [
            monitor.path("Artist - Album - 01 - One.aiff"),
            monitor.path("Artist - Album - 02 - Two.aiff"),
        ];

        monitor.run_cycles(&[true]).await;

        let download = monitor.download().await;
        assert_eq!(
            download.lifecycle_state,
            DownloadLifecycleState::AwaitingImport
        );
        assert_eq!(download.last_error, None);
        assert_eq!(download.cue_sheets[0].status, CueSheetStatus::Split);
        assert_eq!(Monitor::track_paths(&download), tracks);
        let offered: Vec<Vec<PathBuf>> = monitor
            .manual_imports
            .requests
            .borrow()
            .iter()
            .map(|request| request.generated_tracks.clone())
            .collect();
        assert_eq!(offered, [tracks.to_vec()]);
    }
}
