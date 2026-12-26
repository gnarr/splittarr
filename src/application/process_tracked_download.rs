use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::application::ports::{
    CueInputInspector, CueInputSnapshot, CueScanner, CueSplitter, DownloadLog, DownloadStore,
    ManualImportRequest, ManualImportResult, ManualImportTrigger, TrackCleanup,
};
use crate::domain::{
    CueSheet, CueSheetStatus, FailedImportCandidate, InputFileKind, RecordedTrack, SplitOutcome,
    SplitStatus, TrackCleanupStatus, TrackedDownload,
};

pub async fn register_failed_imports<S: DownloadStore>(
    store: &S,
    downloads: &mut Vec<TrackedDownload>,
    candidates: &[FailedImportCandidate],
) -> Result<()> {
    for candidate in candidates {
        if let Some(download) = downloads
            .iter_mut()
            .find(|download| download.download_id == candidate.download_id)
        {
            download.title = candidate.title.clone();
            download.status = candidate.status.clone();
            download.output_path = candidate.output_path.clone();
            download.tracked_download_state = candidate.tracked_download_state.clone();
            store.upsert_tracked_download(download).await?;
            continue;
        }

        let download = TrackedDownload::pending(
            candidate.download_id.clone(),
            candidate.title.clone(),
            candidate.status.clone(),
            candidate.output_path.clone(),
            candidate.tracked_download_state.clone(),
        );
        store.upsert_tracked_download(&download).await?;
        downloads.push(download);
    }

    Ok(())
}

// Partial files are recorded for cleanup but were never published for import.
fn is_published(path: &Path) -> bool {
    path.extension()
        .is_none_or(|extension| extension != "partial")
}

#[allow(clippy::too_many_arguments)]
pub async fn process_tracked_download<S, C, I, P, M, L, X>(
    store: &S,
    scanner: &C,
    inspector: &I,
    splitter: &P,
    cleanup: &X,
    manual_import: &M,
    download_log: &L,
    download: TrackedDownload,
) -> Result<()>
where
    S: DownloadStore,
    C: CueScanner,
    I: CueInputInspector,
    P: CueSplitter,
    X: TrackCleanup,
    M: ManualImportTrigger,
    L: DownloadLog,
{
    store
        .mark_download_processing(&download.download_id)
        .await?;
    let mut log = initial_download_log(&download);
    write_log_best_effort(download_log, &download, &log).await;

    let output_path = PathBuf::from(&download.output_path);
    let scan_root = scan_root_for(&output_path)?;
    append_log_line(&mut log, format!("Scan root: {}", scan_root.display()));
    let mut scan = scanner.find_cue_sheets(&scan_root).await?;

    if output_path.is_file() {
        scan.cue_files = inspector
            .filter_cue_files_for_audio(scan.cue_files, &output_path)
            .await?;
    }

    append_log_line(
        &mut log,
        format!("Discovered cue sheets: {}", scan.cue_files.len()),
    );
    for cue_path in &scan.cue_files {
        append_log_line(&mut log, format!("  - {}", cue_path.display()));
    }
    for error in &scan.errors {
        eprintln!("Scan warning for {}: {error}", download.title);
        append_log_line(&mut log, format!("Scan warning: {error}"));
    }

    if scan.cue_files.is_empty() {
        eprintln!("Failed processing {}: no cue files found", download.title);
        append_log_line(&mut log, "Final state: failed");
        append_log_line(&mut log, "Failure: no cue files found");
        write_log_best_effort(download_log, &download, &log).await;
        store
            .mark_download_failed(&download.download_id, Some("no cue files found"))
            .await?;
        return Ok(());
    }

    let mut all_cues_complete = true;
    let mut failures = Vec::new();
    let mut split_warnings = Vec::new();
    let mut generated_tracks = Vec::new();
    let mut pregaps = Vec::new();
    let mut cue_hints = Vec::new();

    // Discover every source before the first CUE can publish tracks over a later one.
    let mut inputs = Vec::new();
    let mut cues = Vec::new();
    for cue_path in scan.cue_files {
        cue_hints.push(inspector.cue_metadata_hint(&cue_path).await?);
        let cue_sheet = store
            .get_or_create_cue_sheet(&download.download_id, &cue_path)
            .await?;
        let snapshot = snapshot_input_files(
            store,
            inspector,
            &download.download_id,
            &cue_sheet,
            &cue_path,
        )
        .await?;
        inputs.extend(snapshot.audio_inputs.iter().map(|input| input.path.clone()));
        cues.push((cue_path, cue_sheet, snapshot));
    }

    let settings = splitter.settings_key();
    for (cue_path, mut cue_sheet, snapshot) in cues {
        append_log_line(&mut log, "");
        append_log_line(&mut log, format!("Cue: {}", cue_path.display()));
        append_input_snapshot(&mut log, &snapshot);

        // Legacy rejections predate fingerprints. A failed retry can retain stale publications.
        if cue_sheet.status == CueSheetStatus::Failed
            && cue_sheet.split_fingerprint.is_none()
            && cue_sheet
                .tracks
                .iter()
                .any(|track| is_published(Path::new(&track.path)))
        {
            append_log_line(
                &mut log,
                format!(
                    "Split status: already rejected; keeping {} recorded track(s)",
                    cue_sheet.tracks.len()
                ),
            );
            split_warnings.push(format!(
                "{}: {}",
                cue_path.display(),
                cue_sheet.message.as_deref().unwrap_or("split rejected")
            ));
            continue;
        }

        let fingerprint = snapshot
            .content_fingerprint
            .zip(settings.as_ref())
            .map(|(inputs, settings)| format!("v1:{inputs}:{settings}"));
        let unchanged = fingerprint.is_some() && cue_sheet.split_fingerprint == fingerprint;
        cue_sheet.split_fingerprint = fingerprint;
        let mut published = Vec::new();
        if !cue_sheet.tracks.is_empty() {
            match prepare_retry(store, inspector, cleanup, &cue_sheet, &inputs, unchanged).await {
                Ok(paths) => published = paths,
                Err(err) => {
                    let message = format!(
                        "{}: failed to clean up partial tracks: {err:#}",
                        cue_path.display()
                    );
                    append_log_line(&mut log, &message);
                    failures.push(message);
                    all_cues_complete = false;
                    continue;
                }
            }
        }
        if unchanged
            && cue_sheet.status.is_terminal_success()
            && published.len() == cue_sheet.tracks.len()
        {
            append_log_line(
                &mut log,
                format!(
                    "Split status: already {:?}; using {} recorded track(s)",
                    cue_sheet.status,
                    cue_sheet.tracks.len()
                ),
            );
            for track in &cue_sheet.tracks {
                let path = PathBuf::from(&track.path);
                if !is_published(&path) {
                    continue;
                }
                if track.is_pregap {
                    pregaps.push(path.clone());
                }
                generated_tracks.push(path);
            }
            continue;
        }
        cue_sheet.status = if published.is_empty() {
            CueSheetStatus::Pending
        } else {
            CueSheetStatus::Incomplete
        };
        match splitter.split_cue(&cue_path, &inputs, &published).await {
            Ok(result) => match result.status {
                SplitStatus::Failed => {
                    let message = result
                        .message
                        .clone()
                        .unwrap_or_else(|| "split rejected".into());
                    eprintln!(
                        "Failed splitting cue for {} at {}: {message}",
                        download.title,
                        cue_path.display()
                    );
                    append_log_line(&mut log, format!("Split failed: {message}"));
                    for track in &result.tracks {
                        append_log_line(&mut log, format!("  written: {}", track.display()));
                    }
                    let entry = format!("{}: {message}", cue_path.display());
                    if result.tracks.is_empty()
                        || result.tracks.iter().any(|path| !is_published(path))
                    {
                        all_cues_complete = false;
                        failures.push(entry);
                    } else {
                        split_warnings.push(entry);
                    }
                    store_split_result(store, inspector, &cue_sheet, result).await?;
                }
                SplitStatus::Split | SplitStatus::Skipped => {
                    pregaps.extend(result.pregap.clone());
                    let tracks = result.tracks.clone();
                    append_log_line(
                        &mut log,
                        format!(
                            "Split status: {:?}; generated {} track(s)",
                            result.status,
                            result.tracks.len()
                        ),
                    );
                    if let Some(message) = &result.message {
                        append_log_line(&mut log, format!("Split message: {message}"));
                    }
                    for track in &tracks {
                        append_log_line(&mut log, format!("  generated: {}", track.display()));
                    }
                    store_split_result(store, inspector, &cue_sheet, result).await?;
                    generated_tracks.extend(tracks);
                }
                SplitStatus::TracksExist => {
                    let message = result
                        .message
                        .as_deref()
                        .unwrap_or("track files already exist");
                    append_log_line(&mut log, format!("Split skipped: {message}"));
                    all_cues_complete = false;
                    failures.push(format!("{}: {message}", cue_path.display()));
                    store_split_result(store, inspector, &cue_sheet, result).await?;
                }
            },
            Err(err) => {
                all_cues_complete = false;
                let message = err.to_string();
                eprintln!(
                    "Failed splitting cue for {} at {}: {err:#}",
                    download.title,
                    cue_path.display()
                );
                failures.push(format!("{}: {message}", cue_path.display()));
                append_log_line(&mut log, format!("Split failed: {message}"));
                let status = if cue_sheet.status == CueSheetStatus::Incomplete {
                    CueSheetStatus::Incomplete
                } else {
                    CueSheetStatus::Failed
                };
                store
                    .record_cue_result(&cue_sheet, status, Some(&message), &[])
                    .await?;
            }
        }
    }

    let error_message = if failures.is_empty() {
        None
    } else {
        Some(failures.join("; "))
    };
    if all_cues_complete {
        store
            .mark_download_awaiting_import(&download.download_id)
            .await?;
        append_log_line(&mut log, "");
        append_log_line(&mut log, "Final processing state: awaiting_import");
        if !split_warnings.is_empty() {
            let message = split_warnings.join("; ");
            append_log_line(&mut log, format!("Split warnings: {message}"));
            store
                .record_download_warning(&download.download_id, &message)
                .await?;
        }
        append_log_line(
            &mut log,
            format!("Generated tracks total: {}", generated_tracks.len()),
        );
        if !generated_tracks.is_empty() {
            let request = ManualImportRequest {
                download: download.clone(),
                generated_tracks,
                pregaps,
                cue_hints,
            };
            match manual_import.trigger_manual_import(request).await {
                Ok(result) => {
                    println!("Manual import for {}: {result:?}", download.title);
                    append_manual_import_result(&mut log, &result);
                }
                Err(err) => {
                    let message = format!("manual import trigger failed: {err}");
                    eprintln!(
                        "Manual import trigger failed for {}: {err:#}",
                        download.title
                    );
                    append_log_line(&mut log, "");
                    append_log_line(&mut log, "Manual import: failed");
                    append_log_line(&mut log, format!("{err:#}"));
                    store
                        .record_download_warning(&download.download_id, &message)
                        .await?;
                }
            }
        } else {
            append_log_line(
                &mut log,
                "Manual import: skipped because no generated tracks exist",
            );
        }
    } else {
        append_log_line(&mut log, "");
        append_log_line(&mut log, "Final processing state: failed");
        if let Some(error_message) = &error_message {
            append_log_line(&mut log, format!("Failures: {error_message}"));
        }
        store
            .mark_download_failed(&download.download_id, error_message.as_deref())
            .await?;
    }

    write_log_best_effort(download_log, &download, &log).await;
    println!("Done processing {}", download.title);
    Ok(())
}

fn initial_download_log(download: &TrackedDownload) -> String {
    let mut log = String::new();
    append_log_line(&mut log, "Splittarr processing log");
    append_log_line(&mut log, format!("Download ID: {}", download.download_id));
    append_log_line(&mut log, format!("Title: {}", download.title));
    append_log_line(&mut log, format!("Lidarr status: {}", download.status));
    append_log_line(
        &mut log,
        format!("Tracked state: {}", download.tracked_download_state),
    );
    append_log_line(&mut log, format!("Output path: {}", download.output_path));
    append_log_line(&mut log, "");
    log
}

fn append_input_snapshot(log: &mut String, snapshot: &CueInputSnapshot) {
    append_log_line(
        log,
        format!("Cue size bytes: {}", optional_i64(snapshot.cue_size_bytes)),
    );
    append_log_line(
        log,
        format!("Referenced audio inputs: {}", snapshot.audio_inputs.len()),
    );
    for input in &snapshot.audio_inputs {
        append_log_line(
            log,
            format!(
                "  audio: {} ({} bytes)",
                input.path.display(),
                optional_i64(input.size_bytes)
            ),
        );
    }
}

fn append_manual_import_result(log: &mut String, result: &ManualImportResult) {
    append_log_line(log, "");
    match result {
        ManualImportResult::Disabled => {
            append_log_line(log, "Manual import: disabled");
        }
        ManualImportResult::Started {
            imported_track_count,
            diagnostic,
        } => {
            append_log_line(
                log,
                format!("Manual import: started for {imported_track_count} track(s)"),
            );
            append_log_line(log, diagnostic);
        }
        ManualImportResult::Skipped { reason, diagnostic } => {
            append_log_line(log, format!("Manual import: skipped: {reason}"));
            append_log_line(log, diagnostic);
        }
    }
}

fn append_log_line(log: &mut String, line: impl AsRef<str>) {
    log.push_str(line.as_ref());
    log.push('\n');
}

fn optional_i64(value: Option<i64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".into())
}

async fn write_log_best_effort<L: DownloadLog>(
    download_log: &L,
    download: &TrackedDownload,
    content: &str,
) {
    if let Err(err) = download_log.write_download_log(download, content).await {
        eprintln!(
            "Failed writing download log for {}: {err:#}",
            download.title
        );
    }
}

async fn prepare_retry(
    store: &impl DownloadStore,
    inspector: &impl CueInputInspector,
    cleanup: &impl TrackCleanup,
    cue: &CueSheet,
    inputs: &[PathBuf],
    unchanged: bool,
) -> Result<Vec<PathBuf>> {
    let mut published = Vec::new();
    let mut cleared = Vec::new();
    let mut retry = cue.clone();
    'tracks: for track in std::mem::take(&mut retry.tracks) {
        let path = Path::new(&track.path);
        if is_published(path) {
            if unchanged
                && track.partial_identity.is_some()
                && inspector.partial_identity(path).await? == track.partial_identity
                && inspector.file_size(path).await? == track.size_bytes
            {
                published.push(path.to_path_buf());
            }
            continue;
        }
        if matches!(
            track.cleanup_status,
            TrackCleanupStatus::Deleted | TrackCleanupStatus::Missing
        ) {
            cleared.push(track.id);
            continue;
        }
        // A changed CUE may now use an old partial as input. Relinquish ownership.
        for input in inputs {
            if inspector
                .is_same_file(Path::new(&track.path), input)
                .await?
            {
                cleared.push(track.id);
                continue 'tracks;
            }
        }
        retry.tracks.push(track);
    }
    if cleared.is_empty() && retry.tracks.is_empty() {
        return Ok(published);
    }
    let expected = cleared.len() + retry.tracks.len();
    let outcomes = cleanup.cleanup_tracks(&[retry]).await?;
    let mut failures = Vec::new();
    for outcome in outcomes {
        match outcome.status {
            TrackCleanupStatus::Deleted | TrackCleanupStatus::Missing => {
                cleared.push(outcome.track_id)
            }
            TrackCleanupStatus::DeleteFailed | TrackCleanupStatus::Pending => {
                failures.push(outcome.message.unwrap_or(outcome.track_id))
            }
        }
    }
    store.forget_partials(cue, &cleared).await?;
    if !failures.is_empty() {
        return Err(anyhow!("{}", failures.join("; ")));
    }
    anyhow::ensure!(cleared.len() == expected, "incomplete cleanup");
    Ok(published)
}

async fn store_split_result<S: DownloadStore, I: CueInputInspector>(
    store: &S,
    inspector: &I,
    cue_sheet: &CueSheet,
    result: SplitOutcome,
) -> Result<()> {
    let status = match result.status {
        SplitStatus::Split => CueSheetStatus::Split,
        SplitStatus::Skipped => CueSheetStatus::Skipped,
        SplitStatus::Failed | SplitStatus::TracksExist
            if cue_sheet.status == CueSheetStatus::Incomplete =>
        {
            CueSheetStatus::Incomplete
        }
        SplitStatus::Failed
            if result.tracks.iter().any(|p| is_published(p))
                && result.tracks.iter().any(|p| !is_published(p)) =>
        {
            CueSheetStatus::Incomplete
        }
        SplitStatus::TracksExist => CueSheetStatus::TracksExist,
        SplitStatus::Failed => CueSheetStatus::Failed,
    };
    let mut tracks = Vec::with_capacity(result.tracks.len());
    for path in &result.tracks {
        tracks.push(RecordedTrack {
            is_pregap: result.pregap.as_ref() == Some(path),
            partial_identity: inspector.partial_identity(path).await?,
            path: path.to_string_lossy().to_string(),
            size_bytes: inspector.file_size(path).await?,
        });
    }
    store
        .record_cue_result(cue_sheet, status, result.message.as_deref(), &tracks)
        .await
}

async fn snapshot_input_files<S: DownloadStore, I: CueInputInspector>(
    store: &S,
    inspector: &I,
    download_id: &str,
    cue_sheet: &CueSheet,
    cue_path: &Path,
) -> Result<CueInputSnapshot> {
    let snapshot = inspector.snapshot_inputs(cue_path).await?;
    store
        .record_input_file(
            download_id,
            Some(&cue_sheet.id),
            cue_path,
            InputFileKind::Cue,
            snapshot.cue_size_bytes,
        )
        .await?;

    for input in &snapshot.audio_inputs {
        store
            .record_input_file(
                download_id,
                Some(&cue_sheet.id),
                &input.path,
                InputFileKind::Audio,
                input.size_bytes,
            )
            .await?;
    }

    Ok(snapshot)
}

fn scan_root_for(output_path: &Path) -> Result<PathBuf> {
    if output_path.is_dir() {
        return Ok(output_path.to_path_buf());
    }
    if output_path.is_file() {
        return output_path.parent().map(Path::to_path_buf).ok_or_else(|| {
            anyhow!(
                "download output file has no parent directory: {}",
                output_path.display()
            )
        });
    }
    Ok(output_path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use anyhow::Result;
    use tempfile::tempdir;

    use super::process_tracked_download;
    use crate::adapters::filesystem_cleanup::FilesystemTrackCleanup;
    use crate::adapters::filesystem_cue_input_inspector::FilesystemCueInputInspector;
    use crate::adapters::filesystem_cue_reader::FilesystemCueReader;
    use crate::adapters::filesystem_cue_scanner::FilesystemCueScanner;
    use crate::application::ports::{
        CueInputInspector, CueInputSnapshot, CueMetadataHint, CueReferencedAudioInput, CueScanner,
        CueSplitter, DownloadLog, DownloadStore, ManualImportRequest, ManualImportResult,
        ManualImportTrigger,
    };
    use crate::domain::{
        CueSheet, CueSheetStatus, DiscoveredCueSheets, GeneratedTrack, InputFileKind,
        RecordedTrack, SplitOutcome, SplitStatus, TrackCleanupStatus, TrackedDownload,
    };

    #[derive(Default)]
    struct FakeStore {
        states: Mutex<Vec<String>>,
        last_error: Mutex<Option<String>>,
        recorded_cues: Mutex<Vec<String>>,
        recorded_input_files: Mutex<Vec<(String, InputFileKind)>>,
        recorded_tracks: Mutex<Vec<String>>,
        cue_sheets: Mutex<Vec<CueSheet>>,
        warnings: Mutex<Vec<String>>,
    }

    impl DownloadStore for FakeStore {
        async fn load_tracked_downloads(&self) -> Result<Vec<TrackedDownload>> {
            Ok(Vec::new())
        }

        async fn get_tracked_download(
            &self,
            _download_id: &str,
        ) -> Result<Option<TrackedDownload>> {
            Ok(None)
        }

        async fn upsert_tracked_download(&self, _download: &TrackedDownload) -> Result<()> {
            Ok(())
        }

        async fn mark_download_processing(&self, _download_id: &str) -> Result<()> {
            self.states.lock().unwrap().push("processing".into());
            Ok(())
        }

        async fn mark_download_awaiting_import(&self, _download_id: &str) -> Result<()> {
            self.states.lock().unwrap().push("awaiting_import".into());
            Ok(())
        }

        async fn mark_download_cleanup_started(&self, _download_id: &str) -> Result<()> {
            Ok(())
        }

        async fn mark_download_completed(&self, _download_id: &str) -> Result<()> {
            Ok(())
        }

        async fn mark_download_failed(
            &self,
            _download_id: &str,
            last_error: Option<&str>,
        ) -> Result<()> {
            self.states.lock().unwrap().push("failed".into());
            *self.last_error.lock().unwrap() = last_error.map(str::to_owned);
            Ok(())
        }

        async fn record_download_warning(&self, _download_id: &str, message: &str) -> Result<()> {
            self.warnings.lock().unwrap().push(message.to_owned());
            *self.last_error.lock().unwrap() = Some(message.to_owned());
            Ok(())
        }

        async fn get_or_create_cue_sheet(
            &self,
            download_id: &str,
            path: &Path,
        ) -> Result<CueSheet> {
            self.recorded_cues
                .lock()
                .unwrap()
                .push(path.to_string_lossy().to_string());
            if let Some(cue_sheet) = self
                .cue_sheets
                .lock()
                .unwrap()
                .iter()
                .find(|cue_sheet| {
                    cue_sheet.download_id == download_id && cue_sheet.path == path.to_string_lossy()
                })
                .cloned()
            {
                return Ok(cue_sheet);
            }
            Ok(CueSheet {
                split_fingerprint: None,
                id: format!("cue:{}", path.display()),
                download_id: download_id.to_owned(),
                path: path.to_string_lossy().to_string(),
                status: CueSheetStatus::Pending,
                message: None,
                updated_at: "now".into(),
                tracks: Vec::new(),
            })
        }

        async fn record_input_file(
            &self,
            _download_id: &str,
            _cue_sheet_id: Option<&str>,
            path: &Path,
            kind: InputFileKind,
            _size_bytes: Option<i64>,
        ) -> Result<()> {
            self.recorded_input_files
                .lock()
                .unwrap()
                .push((path.to_string_lossy().to_string(), kind));
            Ok(())
        }

        async fn record_cue_result(
            &self,
            _cue_sheet: &CueSheet,
            status: CueSheetStatus,
            message: Option<&str>,
            tracks: &[RecordedTrack],
        ) -> Result<()> {
            self.recorded_tracks
                .lock()
                .unwrap()
                .extend(tracks.iter().map(|track| track.path.clone()));
            if status == CueSheetStatus::Failed {
                *self.last_error.lock().unwrap() = message.map(str::to_owned);
            }
            Ok(())
        }

        async fn forget_partials(&self, _cue: &CueSheet, _ids: &[String]) -> Result<()> {
            unreachable!()
        }

        async fn record_track_cleanup(
            &self,
            _download_id: &str,
            _track_id: &str,
            _status: TrackCleanupStatus,
            _message: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }
    }

    struct FakeScanner {
        roots: Mutex<Vec<PathBuf>>,
        cue_files: Vec<PathBuf>,
    }

    impl CueScanner for FakeScanner {
        async fn find_cue_sheets(&self, root: &Path) -> Result<DiscoveredCueSheets> {
            self.roots.lock().unwrap().push(root.to_path_buf());
            Ok(DiscoveredCueSheets {
                cue_files: self.cue_files.clone(),
                errors: Vec::new(),
            })
        }
    }

    struct FakeInspector {
        matches: Mutex<Vec<(PathBuf, PathBuf)>>,
    }

    impl CueInputInspector for FakeInspector {
        async fn partial_identity(&self, _path: &Path) -> Result<Option<String>> {
            Ok(Some("track".into()))
        }

        async fn file_size(&self, path: &Path) -> Result<Option<i64>> {
            Ok(fs::metadata(path)
                .ok()
                .and_then(|metadata| i64::try_from(metadata.len()).ok()))
        }

        async fn is_same_file(&self, first: &Path, second: &Path) -> Result<bool> {
            Ok(first == second)
        }

        async fn snapshot_inputs(&self, cue_path: &Path) -> Result<CueInputSnapshot> {
            let cue_size_bytes = fs::metadata(cue_path)
                .ok()
                .and_then(|metadata| i64::try_from(metadata.len()).ok());
            let audio_path = cue_path.with_extension("flac");
            let audio_inputs = if audio_path.exists() {
                vec![CueReferencedAudioInput {
                    path: audio_path,
                    size_bytes: Some(5),
                }]
            } else {
                Vec::new()
            };
            Ok(CueInputSnapshot {
                content_fingerprint: Some("inputs".into()),
                cue_size_bytes,
                audio_inputs,
            })
        }

        async fn cue_metadata_hint(&self, cue_path: &Path) -> Result<CueMetadataHint> {
            FilesystemCueInputInspector::new(FilesystemCueReader::default())
                .cue_metadata_hint(cue_path)
                .await
        }

        async fn cue_references_audio_file(
            &self,
            cue_path: &Path,
            audio_path: &Path,
        ) -> Result<bool> {
            self.matches
                .lock()
                .unwrap()
                .push((cue_path.to_path_buf(), audio_path.to_path_buf()));
            Ok(cue_path.file_stem() == audio_path.file_stem())
        }
    }

    struct FakeSplitter {
        calls: Mutex<Vec<PathBuf>>,
    }

    impl CueSplitter for FakeSplitter {
        fn settings_key(&self) -> Option<String> {
            Some("settings".into())
        }

        async fn split_cue(
            &self,
            cue_path: &Path,
            _inputs: &[PathBuf],
            _published: &[PathBuf],
        ) -> Result<SplitOutcome> {
            self.calls.lock().unwrap().push(cue_path.to_path_buf());
            Ok(SplitOutcome {
                pregap: None,
                status: SplitStatus::Split,
                tracks: vec![cue_path.with_file_name("01 - Track.flac")],
                message: None,
            })
        }
    }

    struct RejectingSplitter {
        calls: Mutex<Vec<PathBuf>>,
        written: Vec<PathBuf>,
    }

    impl CueSplitter for RejectingSplitter {
        async fn split_cue(
            &self,
            cue_path: &Path,
            _inputs: &[PathBuf],
            _published: &[PathBuf],
        ) -> Result<SplitOutcome> {
            self.calls.lock().unwrap().push(cue_path.to_path_buf());
            Ok(SplitOutcome {
                pregap: None,
                status: SplitStatus::Failed,
                tracks: self.written.clone(),
                message: Some("shnsplit generated 2 track(s) but cue contains 1 track(s)".into()),
            })
        }
    }

    #[derive(Default)]
    struct FakeManualImport {
        calls: Mutex<Vec<ManualImportRequest>>,
        fail: bool,
    }

    impl ManualImportTrigger for FakeManualImport {
        async fn trigger_manual_import(
            &self,
            request: ManualImportRequest,
        ) -> Result<ManualImportResult> {
            self.calls.lock().unwrap().push(request);
            if self.fail {
                return Err(anyhow::anyhow!("lidarr is unavailable"));
            }
            Ok(ManualImportResult::Started {
                imported_track_count: 1,
                diagnostic: "fake manual import diagnostic".into(),
            })
        }
    }

    #[derive(Default)]
    struct FakeDownloadLog {
        writes: Mutex<Vec<String>>,
    }

    impl DownloadLog for FakeDownloadLog {
        async fn write_download_log(
            &self,
            _download: &TrackedDownload,
            content: &str,
        ) -> Result<()> {
            self.writes.lock().unwrap().push(content.to_owned());
            Ok(())
        }

        async fn delete_download_log(&self, _download: &TrackedDownload) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn processes_file_output_path_using_parent_directory_and_matching_cue() {
        let tmp = tempdir().unwrap();
        let audio_path = tmp.path().join("single.flac");
        let cue_path = tmp.path().join("single.cue");
        fs::write(&audio_path, b"audio").unwrap();
        fs::write(
            &cue_path,
            "FILE \"single.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let store = FakeStore::default();
        let scanner = FakeScanner {
            roots: Mutex::new(Vec::new()),
            cue_files: vec![cue_path.clone()],
        };
        let inspector = FakeInspector {
            matches: Mutex::new(Vec::new()),
        };
        let splitter = FakeSplitter {
            calls: Mutex::new(Vec::new()),
        };
        let manual_import = FakeManualImport::default();
        let download_log = FakeDownloadLog::default();
        let download = TrackedDownload::pending(
            "download-1".into(),
            "Single".into(),
            "completed".into(),
            audio_path.to_string_lossy().to_string(),
            "importFailed".into(),
        );

        process_tracked_download(
            &store,
            &scanner,
            &inspector,
            &splitter,
            &FilesystemTrackCleanup,
            &manual_import,
            &download_log,
            download,
        )
        .await
        .unwrap();

        assert_eq!(
            scanner.roots.lock().unwrap().as_slice(),
            &[tmp.path().to_path_buf()]
        );
        assert_eq!(splitter.calls.lock().unwrap().as_slice(), &[cue_path]);
        assert!(store
            .states
            .lock()
            .unwrap()
            .contains(&"awaiting_import".to_string()));
        assert_eq!(manual_import.calls.lock().unwrap().len(), 1);
        let log_writes = download_log.writes.lock().unwrap();
        assert!(log_writes
            .last()
            .unwrap()
            .contains("fake manual import diagnostic"));
    }

    #[tokio::test]
    async fn processes_file_output_path_with_windows_1251_external_cue() {
        let tmp = tempdir().unwrap();
        let audio_path = tmp.path().join("пісня.flac");
        let cue_path = tmp.path().join("external.cue");
        fs::write(&audio_path, b"audio").unwrap();
        fs::write(&cue_path, WINDOWS_1251_EXTERNAL_CUE).unwrap();

        let store = FakeStore::default();
        let scanner = FilesystemCueScanner::new();
        let inspector = FilesystemCueInputInspector::new(FilesystemCueReader::default());
        let splitter = FakeSplitter {
            calls: Mutex::new(Vec::new()),
        };
        let manual_import = FakeManualImport::default();
        let download_log = FakeDownloadLog::default();
        let download = TrackedDownload::pending(
            "download-legacy".into(),
            "Legacy album".into(),
            "completed".into(),
            audio_path.to_string_lossy().to_string(),
            "importFailed".into(),
        );

        process_tracked_download(
            &store,
            &scanner,
            &inspector,
            &splitter,
            &FilesystemTrackCleanup,
            &manual_import,
            &download_log,
            download,
        )
        .await
        .unwrap();

        assert_eq!(
            splitter.calls.lock().unwrap().as_slice(),
            std::slice::from_ref(&cue_path)
        );
        assert_eq!(fs::read(&cue_path).unwrap(), WINDOWS_1251_EXTERNAL_CUE);
        assert!(store
            .states
            .lock()
            .unwrap()
            .contains(&"awaiting_import".to_string()));
        assert!(store.recorded_input_files.lock().unwrap().contains(&(
            audio_path.to_string_lossy().to_string(),
            InputFileKind::Audio,
        )));

        let manual_import_calls = manual_import.calls.lock().unwrap();
        assert_eq!(manual_import_calls.len(), 1);
        let cue_hint = &manual_import_calls[0].cue_hints[0];
        assert_eq!(cue_hint.path, cue_path);
        assert_eq!(cue_hint.album_title.as_deref(), Some("Збірка"));
        assert_eq!(cue_hint.performer.as_deref(), Some("Виконавець"));
        assert_eq!(cue_hint.track_count, 1);
        assert_eq!(cue_hint.tracks[0].title.as_deref(), Some("Привіт"));
    }

    #[tokio::test]
    async fn file_output_path_without_matching_cue_fails_with_no_cue_files_found() {
        let tmp = tempdir().unwrap();
        let audio_path = tmp.path().join("single.flac");
        let cue_path = tmp.path().join("other.cue");
        fs::write(&audio_path, b"audio").unwrap();
        fs::write(
            &cue_path,
            "FILE \"other.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let store = FakeStore::default();
        let scanner = FakeScanner {
            roots: Mutex::new(Vec::new()),
            cue_files: vec![cue_path],
        };
        let inspector = FakeInspector {
            matches: Mutex::new(Vec::new()),
        };
        let splitter = FakeSplitter {
            calls: Mutex::new(Vec::new()),
        };
        let manual_import = FakeManualImport::default();
        let download_log = FakeDownloadLog::default();
        let download = TrackedDownload::pending(
            "download-1".into(),
            "Single".into(),
            "completed".into(),
            audio_path.to_string_lossy().to_string(),
            "importFailed".into(),
        );

        process_tracked_download(
            &store,
            &scanner,
            &inspector,
            &splitter,
            &FilesystemTrackCleanup,
            &manual_import,
            &download_log,
            download,
        )
        .await
        .unwrap();

        assert_eq!(splitter.calls.lock().unwrap().len(), 0);
        assert_eq!(manual_import.calls.lock().unwrap().len(), 0);
        assert_eq!(
            store.last_error.lock().unwrap().as_deref(),
            Some("no cue files found")
        );
        assert!(download_log
            .writes
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Failure: no cue files found"));
    }

    #[tokio::test]
    async fn file_output_path_ignores_unrelated_cues_in_same_directory() {
        let tmp = tempdir().unwrap();
        let target_audio = tmp.path().join("target.flac");
        let other_audio = tmp.path().join("other.flac");
        let target_cue = tmp.path().join("target.cue");
        let other_cue = tmp.path().join("other.cue");
        fs::write(&target_audio, b"audio").unwrap();
        fs::write(&other_audio, b"audio").unwrap();
        fs::write(
            &target_cue,
            "FILE \"target.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();
        fs::write(
            &other_cue,
            "FILE \"other.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let store = FakeStore::default();
        let scanner = FakeScanner {
            roots: Mutex::new(Vec::new()),
            cue_files: vec![other_cue, target_cue.clone()],
        };
        let inspector = FakeInspector {
            matches: Mutex::new(Vec::new()),
        };
        let splitter = FakeSplitter {
            calls: Mutex::new(Vec::new()),
        };
        let manual_import = FakeManualImport::default();
        let download_log = FakeDownloadLog::default();
        let download = TrackedDownload::pending(
            "download-1".into(),
            "Single".into(),
            "completed".into(),
            target_audio.to_string_lossy().to_string(),
            "importFailed".into(),
        );

        process_tracked_download(
            &store,
            &scanner,
            &inspector,
            &splitter,
            &FilesystemTrackCleanup,
            &manual_import,
            &download_log,
            download,
        )
        .await
        .unwrap();

        assert_eq!(splitter.calls.lock().unwrap().as_slice(), &[target_cue]);
    }

    #[tokio::test]
    async fn manual_import_includes_tracks_from_already_split_cues() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("album.cue");
        let audio_path = tmp.path().join("album.flac");
        let recorded_track = tmp.path().join("01 - Track.flac");
        fs::write(&audio_path, b"audio").unwrap();
        fs::write(&recorded_track, b"track").unwrap();
        fs::write(
            &cue_path,
            "FILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let store = FakeStore::default();
        store.cue_sheets.lock().unwrap().push(CueSheet {
            split_fingerprint: Some("v1:inputs:settings".into()),
            id: "cue-1".into(),
            download_id: "download-1".into(),
            path: cue_path.to_string_lossy().to_string(),
            status: CueSheetStatus::Split,
            message: None,
            updated_at: "now".into(),
            tracks: vec![GeneratedTrack {
                partial_identity: Some("track".into()),
                is_pregap: false,
                id: "track-1".into(),
                cue_sheet_id: "cue-1".into(),
                download_id: "download-1".into(),
                path: recorded_track.to_string_lossy().to_string(),
                size_bytes: Some(5),
                cleanup_status: TrackCleanupStatus::Pending,
                cleanup_message: None,
                deleted_at: None,
            }],
        });
        let scanner = FakeScanner {
            roots: Mutex::new(Vec::new()),
            cue_files: vec![cue_path],
        };
        let inspector = FakeInspector {
            matches: Mutex::new(Vec::new()),
        };
        let splitter = FakeSplitter {
            calls: Mutex::new(Vec::new()),
        };
        let manual_import = FakeManualImport::default();
        let download_log = FakeDownloadLog::default();
        let download = TrackedDownload::pending(
            "download-1".into(),
            "Album".into(),
            "completed".into(),
            tmp.path().to_string_lossy().to_string(),
            "importFailed".into(),
        );

        process_tracked_download(
            &store,
            &scanner,
            &inspector,
            &splitter,
            &FilesystemTrackCleanup,
            &manual_import,
            &download_log,
            download,
        )
        .await
        .unwrap();

        assert!(splitter.calls.lock().unwrap().is_empty());
        let calls = manual_import.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].generated_tracks, vec![recorded_track]);
        assert_eq!(calls[0].cue_hints[0].track_count, 1);
    }

    fn single_track_album(dir: &Path) -> PathBuf {
        let cue_path = dir.join("album.cue");
        fs::write(dir.join("album.flac"), b"audio").unwrap();
        fs::write(
            &cue_path,
            "FILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track\"\n    INDEX 01 00:00:32\n",
        )
        .unwrap();
        cue_path
    }

    async fn process_with_splitter<P: CueSplitter>(
        store: &FakeStore,
        splitter: &P,
        manual_import: &FakeManualImport,
        dir: &Path,
        cue_path: PathBuf,
    ) {
        let scanner = FakeScanner {
            roots: Mutex::new(Vec::new()),
            cue_files: vec![cue_path],
        };
        let inspector = FakeInspector {
            matches: Mutex::new(Vec::new()),
        };
        let download = TrackedDownload::pending(
            "download-1".into(),
            "Album".into(),
            "completed".into(),
            dir.to_string_lossy().to_string(),
            "importFailed".into(),
        );
        process_tracked_download(
            store,
            &scanner,
            &inspector,
            splitter,
            &FilesystemTrackCleanup,
            manual_import,
            &FakeDownloadLog::default(),
            download,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rejected_split_records_its_written_tracks_and_awaits_manual_import() {
        let tmp = tempdir().unwrap();
        let cue_path = single_track_album(tmp.path());
        let written = vec![
            tmp.path().join("00 - pregap.flac"),
            tmp.path().join("01 - Track.flac"),
        ];
        for track in &written {
            fs::write(track, b"track").unwrap();
        }
        let store = FakeStore::default();
        let splitter = RejectingSplitter {
            calls: Mutex::new(Vec::new()),
            written: written.clone(),
        };
        let manual_import = FakeManualImport::default();

        process_with_splitter(&store, &splitter, &manual_import, tmp.path(), cue_path).await;

        let recorded = store.recorded_tracks.lock().unwrap().clone();
        assert_eq!(
            recorded,
            written
                .iter()
                .map(|track| track.to_string_lossy().to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            store.states.lock().unwrap().last().map(String::as_str),
            Some("awaiting_import")
        );
        assert!(store.warnings.lock().unwrap()[0].contains("cue contains 1 track(s)"));
        assert!(manual_import.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cue_with_a_rejected_split_on_disk_is_not_split_again() {
        let tmp = tempdir().unwrap();
        let cue_path = single_track_album(tmp.path());
        let written = tmp.path().join("00 - pregap.flac");
        let store = FakeStore::default();
        store.cue_sheets.lock().unwrap().push(CueSheet {
            split_fingerprint: None,
            id: "cue-1".into(),
            download_id: "download-1".into(),
            path: cue_path.to_string_lossy().to_string(),
            status: CueSheetStatus::Failed,
            message: Some("shnsplit generated 2 track(s) but cue contains 1 track(s)".into()),
            updated_at: "now".into(),
            tracks: vec![GeneratedTrack {
                partial_identity: None,
                is_pregap: false,
                id: "track-1".into(),
                cue_sheet_id: "cue-1".into(),
                download_id: "download-1".into(),
                path: written.to_string_lossy().to_string(),
                size_bytes: Some(5),
                cleanup_status: TrackCleanupStatus::Pending,
                cleanup_message: None,
                deleted_at: None,
            }],
        });
        let splitter = FakeSplitter {
            calls: Mutex::new(Vec::new()),
        };
        let manual_import = FakeManualImport::default();

        process_with_splitter(&store, &splitter, &manual_import, tmp.path(), cue_path).await;

        assert!(splitter.calls.lock().unwrap().is_empty());
        assert!(manual_import.calls.lock().unwrap().is_empty());
        assert_eq!(
            store.states.lock().unwrap().last().map(String::as_str),
            Some("awaiting_import")
        );
        assert!(store.warnings.lock().unwrap()[0].contains("cue contains 1 track(s)"));
    }

    #[tokio::test]
    async fn rejected_split_that_wrote_nothing_is_retried() {
        let tmp = tempdir().unwrap();
        let cue_path = single_track_album(tmp.path());
        let store = FakeStore::default();
        let splitter = RejectingSplitter {
            calls: Mutex::new(Vec::new()),
            written: Vec::new(),
        };
        let manual_import = FakeManualImport::default();

        process_with_splitter(&store, &splitter, &manual_import, tmp.path(), cue_path).await;

        assert_eq!(
            store.states.lock().unwrap().last().map(String::as_str),
            Some("failed")
        );
        assert!(store
            .last_error
            .lock()
            .unwrap()
            .as_deref()
            .unwrap()
            .contains("cue contains 1 track(s)"));
        assert!(store.warnings.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn invalid_cue_snapshot_records_cue_file_and_continues_processing() {
        let tmp = tempdir().unwrap();
        let cue_path = tmp.path().join("broken.cue");
        fs::write(&cue_path, "this is not a valid cue sheet").unwrap();

        let store = FakeStore::default();
        let scanner = FakeScanner {
            roots: Mutex::new(Vec::new()),
            cue_files: vec![cue_path.clone()],
        };
        let inspector = FakeInspector {
            matches: Mutex::new(Vec::new()),
        };
        let splitter = FakeSplitter {
            calls: Mutex::new(Vec::new()),
        };
        let manual_import = FakeManualImport {
            fail: true,
            ..Default::default()
        };
        let download_log = FakeDownloadLog::default();
        let download = TrackedDownload::pending(
            "download-1".into(),
            "Broken".into(),
            "completed".into(),
            tmp.path().to_string_lossy().to_string(),
            "importFailed".into(),
        );

        process_tracked_download(
            &store,
            &scanner,
            &inspector,
            &splitter,
            &FilesystemTrackCleanup,
            &manual_import,
            &download_log,
            download,
        )
        .await
        .unwrap();

        assert_eq!(
            splitter.calls.lock().unwrap().as_slice(),
            std::slice::from_ref(&cue_path)
        );
        assert_eq!(
            store.recorded_input_files.lock().unwrap().as_slice(),
            &[(cue_path.to_string_lossy().to_string(), InputFileKind::Cue)]
        );
        assert!(store
            .states
            .lock()
            .unwrap()
            .contains(&"awaiting_import".to_string()));
        assert_eq!(
            store.warnings.lock().unwrap().as_slice(),
            &["manual import trigger failed: lidarr is unavailable"]
        );
        assert!(download_log
            .writes
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Manual import: failed"));
    }

    const WINDOWS_1251_EXTERNAL_CUE: &[u8] =
        b"PERFORMER \"\xC2\xE8\xEA\xEE\xED\xE0\xE2\xE5\xF6\xFC\"\n\
TITLE \"\xC7\xE1\xB3\xF0\xEA\xE0\"\n\
FILE \"\xEF\xB3\xF1\xED\xFF.flac\" WAVE\n\
  TRACK 01 AUDIO\n\
    TITLE \"\xCF\xF0\xE8\xE2\xB3\xF2\"\n\
    PERFORMER \"\xC2\xE8\xEA\xEE\xED\xE0\xE2\xE5\xF6\xFC\"\n\
    INDEX 01 00:00:00\n";
}
