//! # `ytdlm-rs` — Real-Time `YouTube` SABR UMP Audio Streamer for Rust & Discord Bots
//!
//! Integrates `ytdlm` with Rust Discord voice libraries (`songbird`, `serenity`, `twilight`):
//! 1. **Subprocess Live Pipe (`spawn_stream` / `spawn_stream_with_speed`)**: Spawns `ytdlm stream <url> -o -`
//!    and yields an async `tokio::process::Child` whose `stdout` emits live WebM/Opus audio chunks immediately.
//! 2. **HTTP Stream Gateway (`get_stream_url` / `get_stream_url_with_speed`)**: Returns an HTTP URL
//!    (`http://127.0.0.1:8787/stream?v=...&speed=1.25`) that can be passed directly to
//!    `songbird::input::HttpRequest::new(client, stream_url)`.
//! 3. **Real-Time Speed Control (`0.10x` to `4.00x`)**: Supports fine-grained 2-decimal float speeds
//!    (`0.10`, `0.11`, ..., `4.00`).

mod auth;
mod config;
mod continuous;
mod decipher;
mod error;
mod http3;
mod innertube;
mod input;
mod model;
mod music;
pub mod protocol;
pub mod sabr;
#[cfg(feature = "server")]
mod server;
mod speed;
mod transcode;
pub mod webm;

pub(crate) use auth::unix_time_ms;
pub use auth::{AuthStore, AuthTokens};
pub use config::ClientConfig;

pub(crate) fn perf_trace(message: std::fmt::Arguments<'_>) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("YTDLM_PERF_TRACE").is_some()) {
        let start = START.get_or_init(std::time::Instant::now);
        eprintln!(
            "PERF +{:.1}ms {message}",
            start.elapsed().as_secs_f64() * 1_000.0
        );
    }
}

/// Installs the process-wide rustls crypto provider before any HTTPS client is built.
///
/// The `ring` provider avoids the multi-hundred-millisecond first-use overhead observed with
/// the `aws-lc-rs` provider in fresh processes: cold TLS handshakes measured about
/// 340–390 ms with `aws-lc-rs` versus 64–87 ms with `ring`. Short-lived CLI commands and
/// gateway startup pay this cost once per process, so it directly affects their latency.
pub(crate) fn ensure_crypto_provider() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
pub use continuous::{
    ContinuousAudioEvent, ContinuousAudioStream, TrackProvider, VecTrackProvider,
};
pub use decipher::{PlayerContext, PlayerDecipher, PlayerProgram};
pub use error::{Result, YtdlmError};
pub use innertube::{AuthMode, DeviceCodeInfo, FormatMetadata, InnertubeClient, SabrContext};
pub use input::{extract_video_id, sanitize_filename};
pub use model::{
    AudioFormat, AudioLoopEvent, AudioProgress, SearchResult, StreamOptions, TrackInfo,
};
pub use music::{GuildMusicManager, LoopMode, PlaybackRequest};
pub use protocol::{ProtoField, ProtoValue, UmpResponse, UmpSegment};
use sabr::RefreshSpec;
pub use sabr::{AudioStream, DownloadBuffer, DownloadInfo, SabrSession};
#[cfg(feature = "server")]
pub use server::{ServerConfig, ServerHandle, server_router, start_server};
pub use speed::{
    MAX_PLAYBACK_SPEED, MIN_PLAYBACK_SPEED, SpeedMode, build_atempo_filter, build_speed_filter,
    normalize_speed, parse_speed, parse_speed_checked,
};
pub use transcode::{
    resolve_ffmpeg, transcode_buffer, transcode_buffer_with_itag, transcode_file, transcode_stream,
};

use std::process::Stdio;
use std::{fmt, io, path::Path, sync::Arc};
use tokio::process::{Child, Command};

#[derive(Clone)]
pub struct YtdlmClient {
    pub binary_path: String,
    pub server_url: String,
    /// Default audio itag for `AudioFormat::ClientDefault`; `0` selects automatically.
    pub default_itag: u32,
    pub force_guest: bool,
    pub default_speed: f64,
    config: ClientConfig,
    http: reqwest::Client,
    sabr_http: reqwest::Client,
    innertube: Arc<InnertubeClient>,
    decipher: PlayerDecipher,
}

impl fmt::Debug for YtdlmClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("YtdlmClient")
            .field("binary_path", &self.binary_path)
            .field("server_url", &self.server_url)
            .field("default_itag", &self.default_itag)
            .field("force_guest", &self.force_guest)
            .field("default_speed", &self.default_speed)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Default for YtdlmClient {
    fn default() -> Self {
        Self::from_config(ClientConfig::default())
            .expect("default ytdlm configuration should be valid")
    }
}

impl YtdlmClient {
    /// Creates a client with legacy CLI-helper settings.
    /// Set `default_itag` to `0` for automatic format selection.
    pub fn new(binary_path: impl Into<String>, default_itag: u32, force_guest: bool) -> Self {
        let config = ClientConfig {
            default_itag,
            force_guest,
            ..ClientConfig::default()
        };
        let mut client =
            Self::from_config(config).expect("default ytdlm configuration should be valid");
        client.binary_path = binary_path.into();
        client
    }

    pub fn from_config(config: ClientConfig) -> Result<Self> {
        ensure_crypto_provider();
        let http = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .user_agent(concat!("ytdlm-rs/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let sabr_http = sabr::new_sabr_http_client(config.request_timeout)?;

        let auth_store = config
            .auth_file
            .clone()
            .map(AuthStore::new)
            .unwrap_or_default();
        let decipher = PlayerDecipher::new(http.clone(), config.clone());
        let innertube = Arc::new(InnertubeClient::with_player_decipher(
            http.clone(),
            config.clone(),
            auth_store,
            decipher.clone(),
        ));

        Ok(Self {
            binary_path: "ytdlm".to_string(),
            server_url: "http://127.0.0.1:8787".to_string(),
            default_itag: config.default_itag,
            force_guest: config.force_guest,
            default_speed: normalize_speed(config.default_speed),
            config,
            http,
            sabr_http,
            innertube,
            decipher,
        })
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Creates stream options seeded with this client's configured format, speed, and guest mode.
    pub fn default_stream_options(&self) -> StreamOptions {
        let mut options = StreamOptions::default();
        self.apply_client_defaults(&mut options);
        options
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn innertube_client(&self) -> &InnertubeClient {
        &self.innertube
    }

    /// Warms the YouTube player and one anonymous visitor identifier before first playback.
    pub async fn prewarm(&self) -> Result<()> {
        let (prepared, (), ()) = tokio::join!(
            self.prepare_media_engine(),
            self.innertube.prewarm_guest_visitor(),
            self.innertube.prewarm_search_connection()
        );
        prepared
    }

    async fn prepare_media_engine(&self) -> Result<()> {
        let player = self.decipher.player_context().await?;
        let probe_url =
            url::Url::parse("https://r1.googlevideo.com/videoplayback?n=ytdlm-prewarm-probe")
                .expect("static SABR probe URL is valid");
        self.decipher
            .decipher_sabr_url(&probe_url, &player.player_js_url)
            .await?;

        Ok(())
    }

    /// Searches YouTube and returns anonymous Innertube results.
    pub async fn search_videos(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.innertube.search_videos(query, limit).await
    }

    /// Resolves track information through Innertube without starting a stream.
    pub async fn get_info(&self, target: &str) -> Result<TrackInfo> {
        self.get_info_with_options(target, StreamOptions::default())
            .await
    }

    pub async fn get_info_with_options(
        &self,
        target: &str,
        mut options: StreamOptions,
    ) -> Result<TrackInfo> {
        self.apply_client_defaults(&mut options);
        let context = self.innertube.resolve_context(target, &options).await?;
        Ok(context.track)
    }

    /// Resolves a track and returns a bounded, cancellable stream of WebM/Opus bytes.
    pub async fn stream_audio(
        &self,
        target: &str,
        mut options: StreamOptions,
    ) -> Result<AudioStream> {
        self.apply_client_defaults(&mut options);
        let speed_mode = options.speed_mode;
        let speed = options.speed.unwrap_or(self.default_speed);
        let preserve_pitch = options.preserve_pitch;
        let stream_buffer_bytes = options
            .stream_buffer_bytes
            .unwrap_or(self.config.stream_buffer_bytes)
            .max(1);
        let ffmpeg = if speed_mode == SpeedMode::Container || speed == 1.0 {
            None
        } else {
            resolve_ffmpeg(options.ffmpeg_path.as_deref()).await?
        };
        let use_ffmpeg = transcode::should_transcode(speed, speed_mode, ffmpeg.is_some());
        if speed_mode == SpeedMode::Ffmpeg && speed != 1.0 && ffmpeg.is_none() {
            return Err(YtdlmError::Media(
                "FFmpeg mode was requested but FFmpeg is not installed".into(),
            ));
        }
        let context = self
            .innertube
            .resolve_context_for_media(target, &options)
            .await?;
        let mut session_options = options.clone();
        if use_ffmpeg {
            session_options.speed = Some(1.0);
        }
        let refresh = RefreshSpec {
            innertube: Arc::clone(&self.innertube),
            target: target.to_owned(),
            http: self.sabr_http.clone(),
            decipher: self.decipher.clone(),
            options: session_options.clone(),
        };
        let stream = sabr::open_audio_stream(
            context,
            self.sabr_http.clone(),
            self.decipher.clone(),
            session_options,
            stream_buffer_bytes,
            Some(refresh),
        )
        .await?;
        if use_ffmpeg {
            transcode::transcode_stream_with_capacity(
                stream,
                speed,
                preserve_pitch,
                ffmpeg.as_deref().expect("FFmpeg path exists when selected"),
                stream_buffer_bytes,
            )
            .await
        } else {
            Ok(stream)
        }
    }

    /// Streams audio and invokes `on_progress` from a dedicated blocking worker.
    ///
    /// Progress updates are coalesced to the latest cluster while the callback is busy, so a
    /// slow callback cannot block or grow the audio stream's bounded queues.
    pub async fn stream_audio_with_progress<F>(
        &self,
        target: &str,
        options: StreamOptions,
        on_progress: F,
    ) -> Result<AudioStream>
    where
        F: Fn(AudioProgress) + Send + Sync + 'static,
    {
        let mut stream = self.stream_audio(target, options).await?;
        stream.with_progress_callback(on_progress);
        Ok(stream)
    }

    /// Downloads audio into a seekable WebM/Opus container at `output`.
    pub async fn download_audio(
        &self,
        target: &str,
        output: &Path,
        mut options: StreamOptions,
    ) -> Result<DownloadInfo> {
        self.apply_client_defaults(&mut options);
        sabr::download_audio(
            target,
            output,
            options,
            &self.innertube,
            self.sabr_http.clone(),
            self.decipher.clone(),
        )
        .await
    }

    /// Downloads a seekable WebM/Opus result into memory.
    ///
    /// The full output is retained in the returned `DownloadBuffer`; use file downloads for
    /// long tracks when bounded memory is more important than direct byte access.
    pub async fn download_audio_to_buffer(
        &self,
        target: &str,
        mut options: StreamOptions,
    ) -> Result<DownloadBuffer> {
        self.apply_client_defaults(&mut options);
        sabr::download_audio_to_buffer(
            target,
            options,
            &self.innertube,
            self.sabr_http.clone(),
            self.decipher.clone(),
        )
        .await
    }

    /// Downloads a file and reports coalesced per-cluster progress on a worker task.
    pub async fn download_audio_with_progress<F>(
        &self,
        target: &str,
        output: &Path,
        mut options: StreamOptions,
        on_progress: F,
    ) -> Result<DownloadInfo>
    where
        F: Fn(AudioProgress) + Send + Sync + 'static,
    {
        self.apply_client_defaults(&mut options);
        sabr::download_audio_with_progress(
            target,
            output,
            options,
            &self.innertube,
            self.sabr_http.clone(),
            self.decipher.clone(),
            on_progress,
        )
        .await
    }

    /// Downloads to a filename derived from the resolved artist and title.
    pub async fn download_audio_default(
        &self,
        target: &str,
        directory: &Path,
        mut options: StreamOptions,
    ) -> Result<DownloadInfo> {
        self.apply_client_defaults(&mut options);
        let context = self
            .innertube
            .resolve_context_for_media(target, &options)
            .await?;
        let output = sabr::default_output_path(&context.track, directory);
        sabr::download_context(
            context,
            &output,
            options,
            self.sabr_http.clone(),
            self.decipher.clone(),
        )
        .await
    }

    /// Downloads to a derived filename and reports coalesced per-cluster progress.
    pub async fn download_audio_default_with_progress<F>(
        &self,
        target: &str,
        directory: &Path,
        mut options: StreamOptions,
        on_progress: F,
    ) -> Result<DownloadInfo>
    where
        F: Fn(AudioProgress) + Send + Sync + 'static,
    {
        self.apply_client_defaults(&mut options);
        let context = self
            .innertube
            .resolve_context_for_media(target, &options)
            .await?;
        let output = sabr::default_output_path(&context.track, directory);
        sabr::download_context_with_progress(
            context,
            &output,
            options,
            self.sabr_http.clone(),
            self.decipher.clone(),
            on_progress,
        )
        .await
    }

    /// Streams tracks sequentially from an asynchronous provider.
    pub async fn stream_continuous(
        &self,
        provider: Arc<dyn TrackProvider>,
        mut options: StreamOptions,
    ) -> Result<ContinuousAudioStream> {
        self.apply_client_defaults(&mut options);
        let stream_buffer_bytes = options
            .stream_buffer_bytes
            .unwrap_or(self.config.stream_buffer_bytes)
            .max(1);
        let queue_capacity = stream_buffer_bytes.div_ceil(64 * 1024).clamp(1, 32);
        Ok(continuous::spawn_continuous_stream(
            self.clone(),
            provider,
            options,
            queue_capacity,
        ))
    }

    /// Streams a list continuously, looping the list by default for radio-style playback.
    pub async fn stream_continuous_tracks(
        &self,
        tracks: Vec<String>,
        options: StreamOptions,
    ) -> Result<ContinuousAudioStream> {
        self.stream_continuous(Arc::new(VecTrackProvider::new(tracks, true)), options)
            .await
    }

    /// Streams a list with an explicit playlist loop setting.
    pub async fn stream_continuous_tracks_with_loop(
        &self,
        tracks: Vec<String>,
        loop_playlist: bool,
        options: StreamOptions,
    ) -> Result<ContinuousAudioStream> {
        self.stream_continuous(
            Arc::new(VecTrackProvider::new(tracks, loop_playlist)),
            options,
        )
        .await
    }

    /// Compatibility access to the configured player cache directory.
    pub fn with_player_cache_dir(mut self, path: impl AsRef<Path>) -> Self {
        self.decipher = self.decipher.clone().with_cache_dir(path);
        self.innertube = Arc::new(
            self.innertube
                .as_ref()
                .clone()
                .with_decipher(self.decipher.clone()),
        );
        self
    }

    pub fn with_server_url(mut self, server_url: impl Into<String>) -> Self {
        self.server_url = server_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_default_speed(mut self, speed: f64) -> Self {
        self.default_speed = normalize_speed(speed);
        self.config.default_speed = self.default_speed;
        self
    }

    pub fn with_default_itag(mut self, itag: u32) -> Self {
        self.default_itag = itag;
        self.config.default_itag = itag;
        self
    }

    /// Returns a live HTTP streaming URL (`Content-Type: audio/webm; codecs="opus"`)
    /// suitable for `songbird::input::HttpRequest::new(http_client, url)`.
    pub fn get_stream_url(&self, url_or_query: &str, start_ms: u64) -> String {
        self.get_stream_url_with_speed(url_or_query, start_ms, self.default_speed)
    }

    /// Returns a live HTTP streaming URL with custom playback speed in `[0.10, 4.00]`.
    pub fn get_stream_url_with_speed(
        &self,
        url_or_query: &str,
        start_ms: u64,
        speed: f64,
    ) -> String {
        let options = StreamOptions {
            format: audio_format_for_itag(self.default_itag),
            guest: self.force_guest,
            start_time_ms: start_ms,
            speed: Some(normalize_speed(speed)),
            ..StreamOptions::default()
        };
        self.get_stream_url_with_options(url_or_query, &options)
    }

    /// Returns a gateway stream URL with the supported per-request playback options.
    pub fn get_stream_url_with_options(
        &self,
        url_or_query: &str,
        options: &StreamOptions,
    ) -> String {
        let mut options = options.clone();
        self.apply_client_defaults(&mut options);
        let encoded_v = urlencoding::encode(url_or_query);
        let requested_format = options.format;
        let format_query = match requested_format {
            AudioFormat::BestAudio => "format=bestaudio".to_owned(),
            AudioFormat::ClientDefault => "format=bestaudio".to_owned(),
            format => format!("itag={}", format.itag().unwrap_or(self.default_itag)),
        };
        let guest_flag = if options.guest { "1" } else { "0" };
        let preserve_pitch = if options.preserve_pitch { "1" } else { "0" };
        let loop_flag = if options.loop_track { "1" } else { "0" };
        let speed_mode = match options.speed_mode {
            SpeedMode::Auto => "auto",
            SpeedMode::Ffmpeg => "ffmpeg",
            SpeedMode::Container => "container",
        };
        format!(
            "{}/stream?v={}&{}&guest={}&start={}&speed={:.2}&preservePitch={}&loop={}&speedMode={}",
            self.server_url,
            encoded_v,
            format_query,
            guest_flag,
            options.start_time_ms,
            normalize_speed(options.speed.unwrap_or(self.default_speed)),
            preserve_pitch,
            loop_flag,
            speed_mode,
        )
    }

    /// Fetches track metadata through the legacy `ytdlm` subprocess.
    #[deprecated(note = "use get_info or get_info_with_options for native Rust resolution")]
    pub async fn get_info_legacy(&self, url_or_query: &str) -> io::Result<TrackInfo> {
        let mut cmd = self.base_command();
        let format = self.default_format_arg();
        cmd.args([
            "info",
            url_or_query,
            "-f",
            &format,
            "--speed",
            &format!("{:.2}", self.default_speed),
            "-j",
            "-q",
        ]);
        if self.force_guest {
            cmd.arg("--guest");
        }

        let output = cmd.output().await?;
        if !output.status.success() {
            let err_str = String::from_utf8_lossy(&output.stderr);
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("ytdlm info failed: {}", err_str),
            ));
        }

        serde_json::from_slice::<TrackInfo>(&output.stdout)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Spawns a live real-time WebM/Opus stream on `Child.stdout`.
    /// Starts emitting patched WebM Init + Clusters within ~300ms.
    pub fn spawn_stream(&self, url_or_query: &str, start_ms: u64) -> io::Result<Child> {
        self.spawn_stream_with_speed(url_or_query, start_ms, self.default_speed)
    }

    /// Spawns a live real-time WebM/Opus stream on `Child.stdout` with custom playback speed in `[0.10, 4.00]`.
    pub fn spawn_stream_with_speed(
        &self,
        url_or_query: &str,
        start_ms: u64,
        speed: f64,
    ) -> io::Result<Child> {
        let mut cmd = self.base_command();
        let spd = normalize_speed(speed);
        let format = self.default_format_arg();
        cmd.args([
            "stream",
            url_or_query,
            "-f",
            &format,
            "--start",
            &start_ms.to_string(),
            "--speed",
            &format!("{:.2}", spd),
            "-o",
            "-",
            "-q",
        ]);
        if self.force_guest {
            cmd.arg("--guest");
        }

        cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
    }

    fn base_command(&self) -> Command {
        if self.binary_path.ends_with(".js") {
            let mut c = Command::new("node");
            c.arg(&self.binary_path);
            c
        } else {
            Command::new(&self.binary_path)
        }
    }

    fn default_format_arg(&self) -> String {
        match audio_format_for_itag(self.default_itag) {
            AudioFormat::BestAudio => "bestaudio".to_owned(),
            format => format.itag().unwrap_or(251).to_string(),
        }
    }

    pub(crate) fn apply_client_defaults(&self, options: &mut StreamOptions) {
        if options.format == AudioFormat::ClientDefault {
            options.format = self.config.default_audio_format();
        }
        options.speed = Some(normalize_speed(options.speed.unwrap_or(self.default_speed)));
        options.guest |= self.force_guest;
    }
}

fn audio_format_for_itag(itag: u32) -> AudioFormat {
    match itag {
        0 => AudioFormat::BestAudio,
        774 => AudioFormat::Itag774,
        249 => AudioFormat::Itag249,
        250 => AudioFormat::Itag250,
        _ => AudioFormat::Itag251,
    }
}

#[cfg(test)]
mod client_default_tests {
    use super::*;

    #[test]
    fn client_defaults_fill_default_values_and_preserve_explicit_call_options() {
        let client = YtdlmClient::from_config(ClientConfig {
            default_itag: 774,
            default_speed: 1.5,
            ..ClientConfig::default()
        })
        .unwrap();
        let options = client.default_stream_options();
        assert_eq!(options.format, AudioFormat::Itag774);
        assert_eq!(options.speed, Some(1.5));

        let mut explicit = StreamOptions {
            format: AudioFormat::Itag249,
            speed: Some(2.0),
            ..StreamOptions::default()
        };
        client.apply_client_defaults(&mut explicit);
        assert_eq!(explicit.format, AudioFormat::Itag249);
        assert_eq!(explicit.speed, Some(2.0));

        let mut automatic = StreamOptions {
            format: AudioFormat::BestAudio,
            ..StreamOptions::default()
        };
        client.apply_client_defaults(&mut automatic);
        assert_eq!(automatic.format, AudioFormat::BestAudio);
    }

    #[test]
    fn explicit_normal_speed_overrides_a_client_default_speed() {
        let client = YtdlmClient::from_config(ClientConfig {
            default_speed: 1.5,
            ..ClientConfig::default()
        })
        .unwrap();
        let inherited_url =
            client.get_stream_url_with_options("abcdefghijk", &StreamOptions::default());
        assert!(inherited_url.contains("speed=1.50"));

        let mut options = StreamOptions {
            speed: Some(1.0),
            ..StreamOptions::default()
        };

        client.apply_client_defaults(&mut options);

        assert_eq!(options.speed, Some(1.0));

        let url = client.get_stream_url_with_options("abcdefghijk", &options);
        assert!(url.contains("speed=1.00"));
    }

    #[test]
    fn legacy_helpers_use_the_same_supported_format_fallback_as_native_calls() {
        let client = YtdlmClient::from_config(ClientConfig {
            default_itag: 140,
            ..ClientConfig::default()
        })
        .unwrap();

        assert_eq!(client.default_stream_options().format, AudioFormat::Itag251);
        assert_eq!(client.default_format_arg(), "251");
    }
}
