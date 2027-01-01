use std::path::PathBuf;

use crate::domain::{CdFrames, GeneratedTrack};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCue {
    pub title: Option<String>,
    pub performer: Option<String>,
    pub files: Vec<ParsedCueFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCueFile {
    pub name: String,
    pub tracks: Vec<ParsedCueTrack>,
}

impl ParsedCueFile {
    pub fn has_audio_tracks(&self) -> bool {
        self.tracks.iter().any(|track| track.is_audio)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCueTrack {
    pub number: String,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub is_audio: bool,
    pub index_01: Option<CdFrames>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueSheet {
    pub split_fingerprint: Option<String>,
    pub id: String,
    pub download_id: String,
    pub path: String,
    pub status: CueSheetStatus,
    pub message: Option<String>,
    pub updated_at: String,
    pub tracks: Vec<GeneratedTrack>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueSheetStatus {
    Pending,
    Split,
    Skipped,
    TracksExist,
    Incomplete,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCueSheets {
    pub cue_files: Vec<PathBuf>,
    pub errors: Vec<String>,
}

impl CueSheetStatus {
    pub fn is_terminal_success(self) -> bool {
        matches!(self, Self::Split | Self::Skipped)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputFile {
    pub id: String,
    pub download_id: String,
    pub cue_sheet_id: Option<String>,
    pub path: String,
    pub kind: InputFileKind,
    pub size_bytes: Option<i64>,
    pub captured_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFileKind {
    Cue,
    Audio,
}
