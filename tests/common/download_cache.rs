//! Downloads files once into a target directory and checks them against their SHA-1.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};
use tempfile::NamedTempFile;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("cannot download: {0}")]
    Request(#[from] reqwest::Error),
    #[error("cannot write the download: {0}")]
    Write(#[from] io::Error),
}

#[derive(Debug, Error)]
pub enum ValidationError {
    #[error("cannot read the file: {0}")]
    Read(#[from] io::Error),
    #[error("SHA-1 is {actual}, expected {expected}")]
    Mismatch { expected: String, actual: String },
}

pub struct Downloader {
    dir: PathBuf,
}

impl Default for Downloader {
    fn default() -> Self {
        Self {
            dir: Path::new(env!("CARGO_TARGET_TMPDIR")).join("downloads"),
        }
    }
}

impl Downloader {
    /// Returns the path of `file_name` in the target directory, downloading `url` there first if absent.
    pub async fn download(&self, url: &str, file_name: &str) -> Result<PathBuf, DownloadError> {
        use std::io::Write;

        let path = self.dir.join(file_name);
        if path.exists() {
            return Ok(path);
        }
        fs::create_dir_all(&self.dir)?;
        eprintln!("downloading {file_name} from {url}");
        let mut response = reqwest::get(url).await?.error_for_status()?;
        let mut part = NamedTempFile::new_in(&self.dir)?;
        while let Some(chunk) = response.chunk().await? {
            part.write_all(&chunk)?;
        }
        part.persist(&path).map_err(|err| err.error)?;
        Ok(path)
    }

    /// Fails unless the file at `path` has the SHA-1 `sha1` (lowercase hex).
    pub fn validate(path: &Path, sha1: &str) -> Result<(), ValidationError> {
        let actual: String = Sha1::digest(fs::read(path)?)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if actual != sha1 {
            return Err(ValidationError::Mismatch {
                expected: sha1.to_owned(),
                actual,
            });
        }
        Ok(())
    }
}
