use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;

use splittarr::adapters::filesystem_cleanup::FilesystemTrackCleanup;
use splittarr::adapters::filesystem_cue_input_inspector::FilesystemCueInputInspector;
use splittarr::adapters::filesystem_cue_reader::FilesystemCueReader;
use splittarr::adapters::filesystem_cue_scanner::FilesystemCueScanner;
use splittarr::adapters::filesystem_download_log::FilesystemDownloadLog;
use splittarr::adapters::gnudb_api::GnudbDiscReleaseLookup;
use splittarr::adapters::lidarr_api::LidarrQueueSource;
use splittarr::adapters::musicbrainz_api::FilesystemMusicBrainzDiscReleaseLookup;
use splittarr::adapters::sqlite_download_store::SqliteDownloadStore;
use splittarr::adapters::symphonia_audio_files::SymphoniaAudioFiles;
use splittarr::adapters::web;
use splittarr::application::service::{MonitorService, ProcessingAdapters};
use splittarr::application::split_cue_image::SplitCueImage;
use splittarr::bootstrap::settings::{Cli, PregapSetting, Settings};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let settings = Settings::load(cli.config).context("load settings")?;
    let cue_reader = FilesystemCueReader::new(&settings.cue.legacy_encodings)
        .context("configure CUE legacy encodings")?;
    let split_settings = settings
        .split_settings()
        .with_context(|| format!("parse splitter.format {:?}", settings.splitter.format))?;
    let pregap_label = match settings.splitter.pregap {
        PregapSetting::Discard => "discard",
        PregapSetting::Keep => "keep",
    };
    let disc_release_lookup = Arc::new(GnudbDiscReleaseLookup::new(&settings.gnudb));
    let musicbrainz_lookup = Arc::new(FilesystemMusicBrainzDiscReleaseLookup::new(
        &settings.musicbrainz,
        cue_reader.clone(),
    ));
    let queue_source = LidarrQueueSource::new(&settings.lidarr)
        .with_musicbrainz_disc_release_lookup(musicbrainz_lookup)
        .with_musicbrainz_trust_disc_lookup(settings.musicbrainz.trust_disc_lookup)
        .with_musicbrainz_add_missing_release_group(
            settings.musicbrainz.add_missing_release_group_enabled,
        )
        .with_disc_release_lookup(disc_release_lookup);
    let manual_import = queue_source.clone();
    let download_store =
        SqliteDownloadStore::open(&settings.data_dir).context("initialize Splittarr database")?;
    let web_store = download_store.clone();
    let status_config = web::StatusConfig {
        version: env!("CARGO_PKG_VERSION"),
        data_dir: settings.data_dir.to_string_lossy().into_owned(),
        check_frequency_seconds: settings.check_frequency_seconds,
        download_log_enabled: settings.logging.download_log_enabled,
        lidarr_url: settings.lidarr.url.clone(),
        manual_import_enabled: settings.lidarr.manual_import_enabled,
        musicbrainz_enabled: settings.musicbrainz.disc_lookup_enabled,
        musicbrainz_base_url: settings.musicbrainz.base_url.clone(),
        musicbrainz_trust_disc_lookup: settings.musicbrainz.trust_disc_lookup,
        musicbrainz_add_missing_release_group: settings
            .musicbrainz
            .add_missing_release_group_enabled,
        gnudb_enabled: settings.gnudb.disc_lookup_enabled,
        gnudb_server: settings.gnudb.server.clone(),
        cue_strict: settings.cue.strict,
        cue_legacy_encodings: settings.cue.legacy_encodings.clone(),
        splitter_overwrite: settings.splitter.overwrite,
        splitter_format: settings.splitter.format.clone(),
        splitter_pregap: pregap_label.to_owned(),
    };
    let cue_scanner = FilesystemCueScanner::new();
    let cue_input_inspector = FilesystemCueInputInspector::new(cue_reader.clone());
    let download_log = FilesystemDownloadLog::new(settings.logging.download_log_enabled);
    let cue_splitter = SplitCueImage::new(
        cue_reader.clone(),
        SymphoniaAudioFiles::new(),
        FilesystemCueInputInspector::new(cue_reader.clone()),
        split_settings,
    );
    let track_cleanup = FilesystemTrackCleanup::new();
    let service = MonitorService::new(
        queue_source,
        download_store,
        ProcessingAdapters {
            cue_scanner,
            cue_input_inspector,
            cue_splitter,
            manual_import,
            download_log,
            track_cleanup,
        },
        settings.check_frequency_seconds,
    );
    let listener = tokio::net::TcpListener::bind(&settings.server.bind_address)
        .await
        .with_context(|| format!("bind {}", settings.server.bind_address))?;
    let app = web::router(web_store, status_config);

    println!(
        "Web UI listening on http://{}",
        settings.server.bind_address
    );

    let local = tokio::task::LocalSet::new();
    local.spawn_local(async move {
        if let Err(err) = service.run().await {
            eprintln!("monitor exited: {err:#}");
        }
    });

    local
        .run_until(async move { axum::serve(listener, app).await.context("run web server") })
        .await
}
