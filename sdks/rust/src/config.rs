use std::{path::PathBuf, time::Duration};

use secrecy::SecretString;

use crate::model::AudioFormat;

/// Runtime defaults and resource bounds for a ytdlm client.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// Default audio itag for `AudioFormat::ClientDefault`; `0` selects automatically.
    pub default_itag: u32,
    pub force_guest: bool,
    pub default_speed: f64,
    pub stream_buffer_bytes: usize,
    pub request_timeout: Duration,
    pub guest_pool_size: usize,
    pub player_cache_capacity: usize,
    pub auth_file: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub tv_access_token: Option<SecretString>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            default_itag: 0,
            force_guest: false,
            default_speed: 1.0,
            stream_buffer_bytes: 512 * 1024,
            request_timeout: Duration::from_secs(20),
            guest_pool_size: 16,
            player_cache_capacity: 16,
            auth_file: None,
            cache_dir: None,
            tv_access_token: None,
        }
    }
}

impl ClientConfig {
    /// Resolves the configured itag, using automatic selection when it is `0`.
    pub const fn default_audio_format(&self) -> AudioFormat {
        match self.default_itag {
            0 => AudioFormat::BestAudio,
            774 => AudioFormat::Itag774,
            249 => AudioFormat::Itag249,
            250 => AudioFormat::Itag250,
            251 => AudioFormat::Itag251,
            _ => AudioFormat::Itag251,
        }
    }

    pub fn with_tv_access_token(mut self, token: SecretString) -> Self {
        self.tv_access_token = Some(token);
        self
    }

    pub fn with_default_speed(mut self, speed: f64) -> Self {
        self.default_speed = crate::normalize_speed(speed);
        self
    }
}
