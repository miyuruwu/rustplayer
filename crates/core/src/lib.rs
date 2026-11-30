//! Pure domain types and logic. No I/O, no UI, no audio: fully unit-testable.

pub mod queue;

use std::path::PathBuf;

pub type TrackId = i64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub id: TrackId,
    pub path: Option<PathBuf>,
    pub video_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
    pub liked: bool,
    pub added_at: i64,
}

impl Track {
    pub fn display_artist(&self) -> &str {
        if self.artist.is_empty() {
            "Unknown artist"
        } else {
            &self.artist
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    /// Cycle Off -> All -> One -> Off (what a single repeat button does).
    pub fn cycle(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }
}

/// One search hit from YouTube.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub video_id: String,
    pub title: String,
    pub channel: String,
    pub duration_secs: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ImportedPlaylist {
    pub name: String,
    pub tracks: Vec<ImportedTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedTrack {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub video_id: Option<String>,
}

pub fn is_youtube_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// Lifecycle of one download job.
#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Queued,
    Resolving,
    Downloading { percent: f32, speed: String },
    Converting,
    Tagging,
    Indexing,
    Done { path: PathBuf },
    Failed { reason: String },
}

impl JobState {
    pub fn is_finished(&self) -> bool {
        matches!(self, JobState::Done { .. } | JobState::Failed { .. })
    }

    /// Short human-readable label for the UI.
    pub fn label(&self) -> String {
        match self {
            JobState::Queued => "Queued".into(),
            JobState::Resolving => "Looking up...".into(),
            JobState::Downloading { percent, speed } => {
                if speed.is_empty() {
                    format!("Downloading {percent:.0}%")
                } else {
                    format!("Downloading {percent:.0}% ({speed})")
                }
            }
            JobState::Converting => "Converting to MP3...".into(),
            JobState::Tagging => "Writing tags...".into(),
            JobState::Indexing => "Adding to library...".into(),
            JobState::Done { .. } => "Done".into(),
            JobState::Failed { reason } => format!("Failed: {reason}"),
        }
    }
}

/// Format milliseconds as m:ss (or h:mm:ss).
pub fn format_duration(ms: u64) -> String {
    let total = ms / 1000;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_formatting() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(65_000), "1:05");
        assert_eq!(format_duration(3_725_000), "1:02:05");
    }

    #[test]
    fn repeat_cycles() {
        assert_eq!(RepeatMode::Off.cycle(), RepeatMode::All);
        assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
        assert_eq!(RepeatMode::One.cycle(), RepeatMode::Off);
    }
}
