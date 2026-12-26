use std::path::PathBuf;

use clap::Parser;
use config::{Config, ConfigError, Environment, File};
use directories::ProjectDirs;
use serde::Deserialize;
use thiserror::Error;

use crate::application::ports::CueParsing;
use crate::application::split_cue_image::{ExistingTracks, SplitSettings};
use crate::domain::{Pregap, TrackNamingError};

pub const DEFAULT_LEGACY_ENCODING_LABELS: &[&str] = &["windows-1251", "windows-1250"];

#[derive(Debug, Parser)]
#[command(author, version, about)]
pub struct Cli {
    #[arg(short, long, value_name = "FILE")]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CueSettings {
    pub strict: bool,
    pub legacy_encodings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct LidarrSettings {
    pub url: String,
    pub api_key: String,
    pub queue_page_size: usize,
    pub queue_max_pages: usize,
    pub manual_import_enabled: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SplitterSettings {
    pub overwrite: bool,
    pub format: String,
    pub pregap: PregapSetting,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PregapSetting {
    Discard,
    Keep,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ServerSettings {
    pub bind_address: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct LoggingSettings {
    pub download_log_enabled: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct GnudbSettings {
    pub disc_lookup_enabled: bool,
    pub server: String,
    pub user_email: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MusicBrainzSettings {
    pub disc_lookup_enabled: bool,
    pub base_url: String,
    pub trust_disc_lookup: bool,
    pub add_missing_release_group_enabled: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Settings {
    pub data_dir: PathBuf,
    pub check_frequency_seconds: u64,
    pub server: ServerSettings,
    pub logging: LoggingSettings,
    pub gnudb: GnudbSettings,
    pub musicbrainz: MusicBrainzSettings,
    pub cue: CueSettings,
    pub lidarr: LidarrSettings,
    pub splitter: SplitterSettings,
}

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("could not determine an application data directory")]
    MissingProjectDirs,
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("gnudb.user_email must be a valid email when gnudb.disc_lookup_enabled is true")]
    MissingGnudbUserEmail,
    #[error("gnudb.server must be a hostname or unique code, not a URL or path: {0}")]
    InvalidGnudbServer(String),
    #[error("musicbrainz.base_url must be an HTTP(S) base URL: {0}")]
    InvalidMusicBrainzBaseUrl(String),
    #[error("the [shnsplit] settings (SPLITTARR_SHNSPLIT__*) were replaced by [splitter] (SPLITTARR_SPLITTER__*): rename overwrite and format, and remove path")]
    ShnsplitSettingsReplaced,
}

impl Settings {
    pub fn load(config_file: Option<PathBuf>) -> Result<Self, SettingsError> {
        let dirs = ProjectDirs::from("org", "Gnarr", "Splittarr")
            .ok_or(SettingsError::MissingProjectDirs)?;
        Self::load_with_paths(
            config_file,
            dirs.data_dir().to_path_buf(),
            Some(dirs.config_dir().join("config.toml")),
        )
    }

    fn load_with_paths(
        config_file: Option<PathBuf>,
        default_data_dir: PathBuf,
        project_config_file: Option<PathBuf>,
    ) -> Result<Self, SettingsError> {
        let mut builder = Config::builder()
            .set_default("data_dir", default_data_dir.to_string_lossy().to_string())?
            .set_default("check_frequency_seconds", 60)?
            .set_default("server.bind_address", "127.0.0.1:9899")?
            .set_default("logging.download_log_enabled", true)?
            .set_default("gnudb.disc_lookup_enabled", false)?
            .set_default("gnudb.server", "gnudb.gnudb.org")?
            .set_default("gnudb.user_email", "")?
            .set_default("musicbrainz.disc_lookup_enabled", true)?
            .set_default("musicbrainz.base_url", "https://musicbrainz.org")?
            .set_default("musicbrainz.trust_disc_lookup", false)?
            .set_default("musicbrainz.add_missing_release_group_enabled", false)?
            .set_default("cue.strict", false)?
            .set_default(
                "cue.legacy_encodings",
                DEFAULT_LEGACY_ENCODING_LABELS.to_vec(),
            )?
            .set_default("lidarr.queue_page_size", 100)?
            .set_default("lidarr.queue_max_pages", 100)?
            .set_default("lidarr.manual_import_enabled", true)?
            .set_default("splitter.overwrite", true)?
            .set_default("splitter.format", "%p - %a - %n - %t")?
            .set_default("splitter.pregap", "discard")?
            .add_source(File::with_name("config.toml").required(false))
            .add_source(File::with_name("/config/config.toml").required(false));

        if let Some(path) = project_config_file {
            builder = builder.add_source(File::from(path).required(false));
        }

        if let Some(path) = config_file {
            builder = builder.add_source(File::from(path).required(true));
        }

        let config = builder
            .add_source(
                Environment::with_prefix("SPLITTARR")
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true)
                    .list_separator(",")
                    .with_list_parse_key("cue.legacy_encodings"),
            )
            .build()?;

        if config.get::<config::Value>("shnsplit").is_ok() {
            return Err(SettingsError::ShnsplitSettingsReplaced);
        }
        let mut settings = config.try_deserialize::<Settings>()?;
        settings.cue.legacy_encodings = settings
            .cue
            .legacy_encodings
            .iter()
            .map(|label| label.trim().to_owned())
            .filter(|label| !label.is_empty())
            .collect();
        settings.gnudb.server = normalize_gnudb_server(&settings.gnudb.server)?;
        settings.musicbrainz.base_url =
            normalize_musicbrainz_base_url(&settings.musicbrainz.base_url)?;
        if settings.gnudb.disc_lookup_enabled && !looks_like_email(&settings.gnudb.user_email) {
            return Err(SettingsError::MissingGnudbUserEmail);
        }

        Ok(settings)
    }

    pub fn split_settings(&self) -> Result<SplitSettings, TrackNamingError> {
        Ok(SplitSettings {
            naming: self.splitter.format.parse()?,
            existing_tracks: if self.splitter.overwrite {
                ExistingTracks::Overwrite
            } else {
                ExistingTracks::Keep
            },
            parsing: if self.cue.strict {
                CueParsing::Strict
            } else {
                CueParsing::Lenient
            },
            pregap: match self.splitter.pregap {
                PregapSetting::Discard => Pregap::Discard,
                PregapSetting::Keep => Pregap::Keep,
            },
        })
    }
}

fn normalize_musicbrainz_base_url(value: &str) -> Result<String, SettingsError> {
    let value = value.trim().trim_end_matches('/');
    if !value.starts_with("http://") && !value.starts_with("https://") {
        return Err(SettingsError::InvalidMusicBrainzBaseUrl(value.to_owned()));
    }

    let Some(origin) = value.split("://").nth(1) else {
        return Err(SettingsError::InvalidMusicBrainzBaseUrl(value.to_owned()));
    };
    if origin.is_empty() || origin.contains('/') || origin.contains('?') || origin.contains('#') {
        return Err(SettingsError::InvalidMusicBrainzBaseUrl(value.to_owned()));
    }

    Ok(value.to_owned())
}

fn normalize_gnudb_server(value: &str) -> Result<String, SettingsError> {
    let value = value.trim().trim_end_matches('.');
    if value.is_empty()
        || value.contains("://")
        || value.contains('/')
        || value.contains('?')
        || value.contains('#')
    {
        return Err(SettingsError::InvalidGnudbServer(value.to_owned()));
    }

    if value.eq_ignore_ascii_case("gnudb.gnudb.org")
        || value.to_ascii_lowercase().ends_with(".gnudb.org")
    {
        Ok(value.to_ascii_lowercase())
    } else {
        Ok(format!("{}.gnudb.org", value.to_ascii_lowercase()))
    }
}

fn looks_like_email(value: &str) -> bool {
    let value = value.trim();
    let Some((name, domain)) = value.split_once('@') else {
        return false;
    };
    !name.is_empty() && domain.contains('.') && !domain.ends_with('.')
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;

    use tempfile::tempdir;

    use super::*;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn download_log_is_enabled_by_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            r#"
[lidarr]
url = "http://lidarr"
api_key = "secret"
"#,
        )
        .unwrap();

        let settings =
            Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None).unwrap();

        assert!(settings.logging.download_log_enabled);
        assert!(settings.splitter.overwrite);
        assert_eq!(settings.splitter.format, "%p - %a - %n - %t");
        assert_eq!(settings.splitter.pregap, PregapSetting::Discard);
    }

    #[test]
    fn explicit_config_overrides_defaults() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            r#"
check_frequency_seconds = 5
data_dir = "/tmp/splittarr-data"

[lidarr]
url = "http://lidarr"
api_key = "secret"
queue_page_size = 25
queue_max_pages = 20
manual_import_enabled = true

[server]
bind_address = "127.0.0.1:9899"

[logging]
download_log_enabled = false

[gnudb]
disc_lookup_enabled = true
server = "4ckgj7jx"
user_email = "user@example.com"

[musicbrainz]
disc_lookup_enabled = true
base_url = "https://musicbrainz.example/"
trust_disc_lookup = true
add_missing_release_group_enabled = true

[cue]
strict = true
legacy_encodings = ["windows-1250", "iso-8859-2"]

[splitter]
overwrite = false
format = "%n - %t"
pregap = "keep"
"#,
        )
        .unwrap();

        let settings =
            Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None).unwrap();

        assert_eq!(settings.check_frequency_seconds, 5);
        assert_eq!(settings.data_dir, PathBuf::from("/tmp/splittarr-data"));
        assert_eq!(settings.server.bind_address, "127.0.0.1:9899");
        assert!(!settings.logging.download_log_enabled);
        assert!(settings.gnudb.disc_lookup_enabled);
        assert_eq!(settings.gnudb.server, "4ckgj7jx.gnudb.org");
        assert_eq!(settings.gnudb.user_email, "user@example.com");
        assert!(settings.musicbrainz.disc_lookup_enabled);
        assert_eq!(settings.musicbrainz.base_url, "https://musicbrainz.example");
        assert!(settings.musicbrainz.trust_disc_lookup);
        assert!(settings.musicbrainz.add_missing_release_group_enabled);
        assert!(settings.cue.strict);
        assert_eq!(
            settings.cue.legacy_encodings,
            ["windows-1250", "iso-8859-2"]
        );
        assert_eq!(settings.lidarr.url, "http://lidarr");
        assert_eq!(settings.lidarr.queue_page_size, 25);
        assert_eq!(settings.lidarr.queue_max_pages, 20);
        assert!(settings.lidarr.manual_import_enabled);
        assert!(!settings.splitter.overwrite);
        assert_eq!(settings.splitter.format, "%n - %t");
        assert_eq!(settings.splitter.pregap, PregapSetting::Keep);
    }

    #[test]
    fn environment_overrides_config_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            r#"
check_frequency_seconds = 5

[lidarr]
url = "http://from-file"
api_key = "file-secret"
"#,
        )
        .unwrap();

        std::env::set_var("SPLITTARR_CHECK_FREQUENCY_SECONDS", "9");
        std::env::set_var("SPLITTARR_LIDARR__URL", "http://from-env");
        std::env::set_var("SPLITTARR_LIDARR__MANUAL_IMPORT_ENABLED", "true");
        std::env::set_var("SPLITTARR_LOGGING__DOWNLOAD_LOG_ENABLED", "false");
        std::env::set_var("SPLITTARR_GNUDB__DISC_LOOKUP_ENABLED", "true");
        std::env::set_var("SPLITTARR_GNUDB__SERVER", "abcd1234.gnudb.org");
        std::env::set_var("SPLITTARR_GNUDB__USER_EMAIL", "env@example.com");
        std::env::set_var("SPLITTARR_MUSICBRAINZ__DISC_LOOKUP_ENABLED", "true");
        std::env::set_var("SPLITTARR_MUSICBRAINZ__BASE_URL", "http://mb-env/");
        std::env::set_var("SPLITTARR_MUSICBRAINZ__TRUST_DISC_LOOKUP", "true");
        std::env::set_var(
            "SPLITTARR_MUSICBRAINZ__ADD_MISSING_RELEASE_GROUP_ENABLED",
            "true",
        );
        std::env::set_var("SPLITTARR_SERVER__BIND_ADDRESS", "0.0.0.0:1234");
        std::env::set_var("SPLITTARR_CUE__LEGACY_ENCODINGS", "windows-1250,iso-8859-2");
        std::env::set_var("SPLITTARR_SPLITTER__PREGAP", "keep");

        let settings =
            Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None).unwrap();

        std::env::remove_var("SPLITTARR_CHECK_FREQUENCY_SECONDS");
        std::env::remove_var("SPLITTARR_LIDARR__URL");
        std::env::remove_var("SPLITTARR_LIDARR__MANUAL_IMPORT_ENABLED");
        std::env::remove_var("SPLITTARR_LOGGING__DOWNLOAD_LOG_ENABLED");
        std::env::remove_var("SPLITTARR_GNUDB__DISC_LOOKUP_ENABLED");
        std::env::remove_var("SPLITTARR_GNUDB__SERVER");
        std::env::remove_var("SPLITTARR_GNUDB__USER_EMAIL");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__DISC_LOOKUP_ENABLED");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__BASE_URL");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__TRUST_DISC_LOOKUP");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__ADD_MISSING_RELEASE_GROUP_ENABLED");
        std::env::remove_var("SPLITTARR_SERVER__BIND_ADDRESS");
        std::env::remove_var("SPLITTARR_CUE__LEGACY_ENCODINGS");
        std::env::remove_var("SPLITTARR_SPLITTER__PREGAP");

        assert_eq!(settings.check_frequency_seconds, 9);
        assert_eq!(settings.splitter.pregap, PregapSetting::Keep);
        assert_eq!(settings.lidarr.url, "http://from-env");
        assert_eq!(settings.lidarr.api_key, "file-secret");
        assert!(settings.lidarr.manual_import_enabled);
        assert!(!settings.logging.download_log_enabled);
        assert!(settings.gnudb.disc_lookup_enabled);
        assert_eq!(settings.gnudb.server, "abcd1234.gnudb.org");
        assert_eq!(settings.gnudb.user_email, "env@example.com");
        assert!(settings.musicbrainz.disc_lookup_enabled);
        assert_eq!(settings.musicbrainz.base_url, "http://mb-env");
        assert!(settings.musicbrainz.trust_disc_lookup);
        assert!(settings.musicbrainz.add_missing_release_group_enabled);
        assert_eq!(settings.server.bind_address, "0.0.0.0:1234");
        assert_eq!(
            settings.cue.legacy_encodings,
            ["windows-1250", "iso-8859-2"]
        );
    }

    #[test]
    fn settings_left_under_the_replaced_shnsplit_section_stop_the_load() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let with_old_section = tmp.path().join("old.toml");
        let current = tmp.path().join("current.toml");
        let lidarr = "[lidarr]\nurl = \"http://lidarr\"\napi_key = \"secret\"\n";
        fs::write(
            &with_old_section,
            format!("{lidarr}\n[shnsplit]\nformat = \"%n - %t\"\n"),
        )
        .unwrap();
        fs::write(&current, lidarr).unwrap();

        let from_file =
            Settings::load_with_paths(Some(with_old_section), tmp.path().join("default"), None)
                .unwrap_err();
        std::env::set_var("SPLITTARR_SHNSPLIT__OVERWRITE", "false");
        let from_environment =
            Settings::load_with_paths(Some(current.clone()), tmp.path().join("default"), None);
        std::env::remove_var("SPLITTARR_SHNSPLIT__OVERWRITE");
        let without = Settings::load_with_paths(Some(current), tmp.path().join("default"), None);

        assert!(matches!(from_file, SettingsError::ShnsplitSettingsReplaced));
        assert!(from_file.to_string().contains("[splitter]"));
        assert!(matches!(
            from_environment,
            Err(SettingsError::ShnsplitSettingsReplaced)
        ));
        assert!(without.is_ok());
    }

    #[test]
    fn a_scalar_left_under_the_replaced_shnsplit_key_stops_the_load() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let with_old_scalar = tmp.path().join("scalar.toml");
        fs::write(
            &with_old_scalar,
            "shnsplit = \"shnsplit\"\n[lidarr]\nurl = \"http://lidarr\"\napi_key = \"secret\"\n",
        )
        .unwrap();

        let loaded =
            Settings::load_with_paths(Some(with_old_scalar), tmp.path().join("default"), None);

        assert!(
            matches!(loaded, Err(SettingsError::ShnsplitSettingsReplaced)),
            "{loaded:?}"
        );
    }

    #[test]
    fn an_unknown_pregap_setting_stops_the_load() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            "[lidarr]\nurl = \"http://lidarr\"\napi_key = \"secret\"\n\n[splitter]\npregap = \"append\"\n",
        )
        .unwrap();

        let err = Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None)
            .unwrap_err();

        assert!(matches!(err, SettingsError::Config(_)), "{err}");
        assert!(err.to_string().contains("append"), "{err}");
    }

    fn load_with_splitting(cue_and_splitter: &str) -> Settings {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            format!("[lidarr]\nurl = \"http://lidarr\"\napi_key = \"secret\"\n{cue_and_splitter}"),
        )
        .unwrap();
        Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None).unwrap()
    }

    #[test]
    fn every_splitting_setting_reaches_the_splitter() {
        let one_way = load_with_splitting(
            "[cue]\nstrict = false\n[splitter]\noverwrite = true\nformat = \"%n\"\npregap = \"discard\"\n",
        )
        .split_settings()
        .unwrap();
        let the_other = load_with_splitting(
            "[cue]\nstrict = true\n[splitter]\noverwrite = false\nformat = \"%t\"\npregap = \"keep\"\n",
        )
        .split_settings()
        .unwrap();

        assert_eq!(one_way.parsing, CueParsing::Lenient);
        assert_eq!(one_way.existing_tracks, ExistingTracks::Overwrite);
        assert_eq!(one_way.naming, "%n".parse().unwrap());
        assert_eq!(one_way.pregap, Pregap::Discard);
        assert_eq!(the_other.parsing, CueParsing::Strict);
        assert_eq!(the_other.existing_tracks, ExistingTracks::Keep);
        assert_eq!(the_other.naming, "%t".parse().unwrap());
        assert_eq!(the_other.pregap, Pregap::Keep);
    }

    #[test]
    fn a_track_format_with_an_unknown_placeholder_is_refused() {
        let settings = load_with_splitting("[splitter]\nformat = \"%x\"\n");

        assert_eq!(
            settings.split_settings().unwrap_err(),
            TrackNamingError::UnknownPlaceholder {
                format: "%x".into(),
                placeholder: 'x',
            }
        );
    }

    #[test]
    fn gnudb_lookup_is_disabled_by_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            r#"
[lidarr]
url = "http://lidarr"
api_key = "secret"
"#,
        )
        .unwrap();

        let settings =
            Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None).unwrap();

        assert!(!settings.gnudb.disc_lookup_enabled);
        assert_eq!(settings.gnudb.server, "gnudb.gnudb.org");
        assert_eq!(settings.gnudb.user_email, "");
        assert!(settings.musicbrainz.disc_lookup_enabled);
        assert_eq!(settings.musicbrainz.base_url, "https://musicbrainz.org");
        assert!(!settings.musicbrainz.trust_disc_lookup);
        assert!(!settings.musicbrainz.add_missing_release_group_enabled);
        assert_eq!(
            settings.cue.legacy_encodings,
            ["windows-1251", "windows-1250"]
        );
        assert!(settings.lidarr.manual_import_enabled);
    }

    #[test]
    fn blank_legacy_encodings_environment_disables_fallbacks() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            r#"
[lidarr]
url = "http://lidarr"
api_key = "secret"
"#,
        )
        .unwrap();

        std::env::set_var("SPLITTARR_CUE__LEGACY_ENCODINGS", "");
        let disabled =
            Settings::load_with_paths(Some(config_path.clone()), tmp.path().join("default"), None)
                .unwrap();
        std::env::set_var("SPLITTARR_CUE__LEGACY_ENCODINGS", " windows-1250 , ");
        let padded =
            Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None).unwrap();
        std::env::remove_var("SPLITTARR_CUE__LEGACY_ENCODINGS");

        assert!(disabled.cue.legacy_encodings.is_empty());
        assert_eq!(padded.cue.legacy_encodings, ["windows-1250"]);
    }

    #[test]
    fn gnudb_server_normalizes_bare_code_and_hostname() {
        assert_eq!(
            normalize_gnudb_server("4ckgj7jx").unwrap(),
            "4ckgj7jx.gnudb.org"
        );
        assert_eq!(
            normalize_gnudb_server("4ckgj7jx.gnudb.org").unwrap(),
            "4ckgj7jx.gnudb.org"
        );
        assert_eq!(
            normalize_gnudb_server("GNUDB.GNUDB.ORG").unwrap(),
            "gnudb.gnudb.org"
        );
    }

    #[test]
    fn gnudb_server_rejects_url_or_path_values() {
        assert!(matches!(
            normalize_gnudb_server("https://gnudb.gnudb.org/~cddb/cddb.cgi"),
            Err(SettingsError::InvalidGnudbServer(_))
        ));
        assert!(matches!(
            normalize_gnudb_server("gnudb.gnudb.org/~cddb/cddb.cgi"),
            Err(SettingsError::InvalidGnudbServer(_))
        ));
    }

    #[test]
    fn musicbrainz_base_url_normalizes_origin() {
        assert_eq!(
            normalize_musicbrainz_base_url("https://musicbrainz.org/").unwrap(),
            "https://musicbrainz.org"
        );
        assert_eq!(
            normalize_musicbrainz_base_url("http://musicbrainz.example").unwrap(),
            "http://musicbrainz.example"
        );
    }

    #[test]
    fn musicbrainz_base_url_rejects_path_query_or_fragment() {
        for value in [
            "https://musicbrainz.org/ws/2",
            "https://musicbrainz.org?x=y",
            "https://musicbrainz.org#fragment",
        ] {
            assert!(matches!(
                normalize_musicbrainz_base_url(value),
                Err(SettingsError::InvalidMusicBrainzBaseUrl(_))
            ));
        }
    }

    #[test]
    fn gnudb_lookup_requires_user_email_when_enabled() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_test_env();
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("splittarr.toml");
        fs::write(
            &config_path,
            r#"
[lidarr]
url = "http://lidarr"
api_key = "secret"

[gnudb]
disc_lookup_enabled = true
"#,
        )
        .unwrap();

        let err = Settings::load_with_paths(Some(config_path), tmp.path().join("default"), None)
            .unwrap_err();

        assert!(matches!(err, SettingsError::MissingGnudbUserEmail));
    }

    fn clear_test_env() {
        std::env::remove_var("SPLITTARR_CHECK_FREQUENCY_SECONDS");
        std::env::remove_var("SPLITTARR_LIDARR__URL");
        std::env::remove_var("SPLITTARR_LIDARR__MANUAL_IMPORT_ENABLED");
        std::env::remove_var("SPLITTARR_LOGGING__DOWNLOAD_LOG_ENABLED");
        std::env::remove_var("SPLITTARR_GNUDB__DISC_LOOKUP_ENABLED");
        std::env::remove_var("SPLITTARR_GNUDB__SERVER");
        std::env::remove_var("SPLITTARR_GNUDB__USER_EMAIL");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__DISC_LOOKUP_ENABLED");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__BASE_URL");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__TRUST_DISC_LOOKUP");
        std::env::remove_var("SPLITTARR_MUSICBRAINZ__ADD_MISSING_RELEASE_GROUP_ENABLED");
        std::env::remove_var("SPLITTARR_SERVER__BIND_ADDRESS");
        std::env::remove_var("SPLITTARR_CUE__LEGACY_ENCODINGS");
        std::env::remove_var("SPLITTARR_SPLITTER__PREGAP");
        std::env::remove_var("SPLITTARR_SHNSPLIT__OVERWRITE");
    }
}
