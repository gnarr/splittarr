pub mod audio;
pub mod cue;
pub mod download;
pub mod processing;
pub mod split_plan;
pub mod track;

pub use audio::{AudioEncoding, AudioFormat, CdFrames};
pub use cue::{
    CueSheet, CueSheetStatus, DiscoveredCueSheets, InputFile, InputFileKind, ParsedCue,
    ParsedCueFile, ParsedCueTrack,
};
pub use download::{DownloadLifecycleState, TrackedDownload};
pub use processing::{FailedImportCandidate, QueueSnapshot, SplitOutcome, SplitStatus};
pub use split_plan::{plan_split, PlannedTrack, Pregap, SplitPlan, TrackNaming, TrackNamingError};
pub use track::{GeneratedTrack, RecordedTrack, TrackCleanupOutcome, TrackCleanupStatus};
