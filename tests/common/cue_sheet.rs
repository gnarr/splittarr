//! CUE sheets built from FILE and TRACK entries whose INDEX times are CD frames from the start of their FILE.

use std::fmt::Write;
use std::path::Path;

use encoding_rs::Encoding;

use crate::common::audio::{write_file, CD_FRAMES_PER_SECOND};

#[derive(Debug, Clone)]
pub(crate) struct CueTrack {
    pub(crate) mode: &'static str,
    pub(crate) title: Option<String>,
    pub(crate) pregap_start: Option<u64>,
    pub(crate) start: u64,
}

impl CueTrack {
    pub(crate) fn audio(title: &str, start: u64) -> Self {
        Self {
            mode: "AUDIO",
            title: Some(title.to_owned()),
            pregap_start: None,
            start,
        }
    }

    pub(crate) fn data(start: u64) -> Self {
        Self {
            mode: "MODE1/2352",
            title: None,
            pregap_start: None,
            start,
        }
    }

    pub(crate) fn with_pregap_from(mut self, pregap_start: u64) -> Self {
        self.pregap_start = Some(pregap_start);
        self
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CueFile {
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    pub(crate) tracks: Vec<CueTrack>,
}

impl CueFile {
    pub(crate) fn wave(name: &str, tracks: Vec<CueTrack>) -> Self {
        Self {
            name: name.to_owned(),
            kind: "WAVE",
            tracks,
        }
    }

    pub(crate) fn binary(name: &str, tracks: Vec<CueTrack>) -> Self {
        Self {
            name: name.to_owned(),
            kind: "BINARY",
            tracks,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CueSheet {
    pub(crate) performer: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) extra_lines: Vec<String>,
    pub(crate) files: Vec<CueFile>,
}

impl CueSheet {
    pub(crate) fn album(files: Vec<CueFile>) -> Self {
        Self {
            performer: Some("Artist".to_owned()),
            title: Some("Album".to_owned()),
            extra_lines: Vec::new(),
            files,
        }
    }

    pub(crate) fn text(&self) -> String {
        const INFALLIBLE: &str = "writing to a String cannot fail";
        let mut text = String::new();
        for line in &self.extra_lines {
            writeln!(text, "{line}").expect(INFALLIBLE);
        }
        if let Some(performer) = &self.performer {
            writeln!(text, "PERFORMER \"{performer}\"").expect(INFALLIBLE);
        }
        if let Some(title) = &self.title {
            writeln!(text, "TITLE \"{title}\"").expect(INFALLIBLE);
        }
        let mut number = 1;
        for file in &self.files {
            writeln!(text, "FILE \"{}\" {}", file.name, file.kind).expect(INFALLIBLE);
            for track in &file.tracks {
                writeln!(text, "  TRACK {number:02} {}", track.mode).expect(INFALLIBLE);
                if let Some(title) = &track.title {
                    writeln!(text, "    TITLE \"{title}\"").expect(INFALLIBLE);
                }
                if let Some(pregap_start) = track.pregap_start {
                    writeln!(text, "    INDEX 00 {}", timestamp(pregap_start)).expect(INFALLIBLE);
                }
                writeln!(text, "    INDEX 01 {}", timestamp(track.start)).expect(INFALLIBLE);
                number += 1;
            }
        }
        text
    }

    pub(crate) fn write(&self, path: &Path) {
        write_file(path, self.text().as_bytes());
    }

    pub(crate) fn write_encoded(&self, path: &Path, label: &str) {
        let encoding = Encoding::for_label(label.as_bytes())
            .unwrap_or_else(|| panic!("{label} is not an encoding label"));
        let text = self.text();
        let (bytes, _, unmappable) = encoding.encode(&text);
        assert!(!unmappable, "the cue sheet cannot be written in {label}");
        write_file(path, &bytes);
    }
}

fn timestamp(cd_frames: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        cd_frames / CD_FRAMES_PER_SECOND / 60,
        cd_frames / CD_FRAMES_PER_SECOND % 60,
        cd_frames % CD_FRAMES_PER_SECOND
    )
}
