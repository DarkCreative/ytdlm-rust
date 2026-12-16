use std::path::PathBuf;

use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::speed::SpeedMode;

/// Resolved YouTube audio track metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    #[serde(alias = "id")]
    pub video_id: String,
    #[serde(default)]
    pub url: String,
    pub title: String,
    #[serde(alias = "uploader")]
    pub author: String,
    #[serde(default)]
    pub duration_sec: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub effective_duration_ms: u64,
    pub itag: u32,
    #[serde(default)]
    pub is_guest: bool,
    pub mode: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub bitrate: u64,
    #[serde(default)]
    pub sample_rate: u32,
    #[serde(default)]
    pub channels: u32,
    #[serde(default = "default_speed")]
    pub speed: f64,
    #[serde(default = "default_preserve_pitch")]
    pub preserve_pitch: bool,
    #[serde(default)]
    pub atempo_filter: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
}

const fn default_speed() -> f64 {
    1.0
}

const fn default_preserve_pitch() -> bool {
    true
}

/// A result returned by anonymous YouTube search.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub video_id: String,
    #[serde(default)]
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub duration_text: Option<String>,
    #[serde(default)]
    pub duration_sec: u64,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Progress emitted as the SABR worker assembles source WebM clusters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioProgress {
    pub buffered_ms: u64,
    pub duration_ms: u64,
    pub percent: u8,
    pub bytes: u64,
    pub itag: u32,
}

/// Latest completed loop of a single-track `AudioStream`.
#[derive(Debug, Clone)]
pub struct AudioLoopEvent {
    pub iteration: u64,
    pub info: TrackInfo,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AudioFormat {
    /// Use the format configured on `YtdlmClient`.
    #[default]
    ClientDefault,
    Itag251,
    Itag250,
    Itag249,
    Itag774,
    /// Select Premium when authorized, otherwise select guest audio.
    BestAudio,
}

impl AudioFormat {
    pub const fn itag(self) -> Option<u32> {
        match self {
            Self::Itag251 => Some(251),
            Self::Itag250 => Some(250),
            Self::Itag249 => Some(249),
            Self::Itag774 => Some(774),
            Self::ClientDefault | Self::BestAudio => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamOptions {
    /// `ClientDefault` inherits client configuration. `BestAudio` explicitly
    /// requests automatic format selection.
    pub format: AudioFormat,
    pub guest: bool,
    pub strict_hq: bool,
    pub start_time_ms: u64,
    /// Per-call speed override. `None` inherits the client default; `Some(1.0)` explicitly selects
    /// normal speed.
    pub speed: Option<f64>,
    pub preserve_pitch: bool,
    pub speed_mode: SpeedMode,
    pub loop_track: bool,
    /// Per-stream buffer target; `None` uses `ClientConfig::stream_buffer_bytes`.
    pub stream_buffer_bytes: Option<usize>,
    pub access_token: Option<SecretString>,
    pub ffmpeg_path: Option<PathBuf>,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            format: AudioFormat::ClientDefault,
            guest: false,
            strict_hq: false,
            start_time_ms: 0,
            speed: None,
            preserve_pitch: true,
            speed_mode: SpeedMode::Auto,
            loop_track: false,
            stream_buffer_bytes: None,
            access_token: None,
            ffmpeg_path: None,
        }
    }
}
