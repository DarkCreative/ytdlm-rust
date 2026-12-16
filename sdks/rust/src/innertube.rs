use std::{
    collections::{HashMap, VecDeque},
    fmt,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use reqwest::{Client, Response, header};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio::{sync::Mutex, time::Instant};
use url::Url;

use crate::{
    AudioFormat, AuthStore, AuthTokens, ClientConfig, Result, SearchResult, StreamOptions,
    TrackInfo, YtdlmError,
    decipher::{PlayerContext, PlayerDecipher},
    extract_video_id,
    http3::Http3Client,
    normalize_speed, unix_time_ms,
};

const TV_CLIENT_VERSION: &str = "7.20260728.17.00";
const TV_USER_AGENT: &str = "Mozilla/5.0 (SMART-TV; Linux; Tizen 5.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/5.0 TV Safari/538.1";
const TV_OAUTH_CLIENT_ID: &str =
    "861556708454-d6dlm3lh05idd8npek18k6be8ba3oc68.apps.googleusercontent.com";
const TV_OAUTH_CLIENT_SECRET: &str = "SboVhoG9s0rNafixCSGGKXAT";
const TV_OAUTH_SCOPE: &str =
    "http://gdata.youtube.com https://www.googleapis.com/auth/youtube-paid-content";
const VISITOR_TTL: Duration = Duration::from_secs(25 * 60);
const VISITOR_POOL_TARGET: usize = 4;
const VISITOR_POOL_MAX: usize = 16;
const SEARCH_RESULT_CACHE_TTL: Duration = Duration::from_secs(15);
const SEARCH_RESULT_CACHE_CAPACITY: usize = 64;
const GUEST_CONTEXT_CACHE_TTL: Duration = Duration::from_secs(5);
const GUEST_CONTEXT_CACHE_CAPACITY: usize = 32;
const PLAYER_RESPONSE_LIMIT: usize = 16 * 1024 * 1024;
const SEARCH_RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
static VISITOR_PATTERN: OnceLock<regex::Regex> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Guest,
    Authenticated,
}

#[derive(Debug, Clone)]
pub struct FormatMetadata {
    pub itag: u32,
    pub mime_type: String,
    pub bitrate: u64,
    pub content_length: u64,
    pub sample_rate: u32,
    pub channels: u32,
    pub last_modified: u64,
    pub xtags: Option<String>,
}

/// Resolved playback data. It contains no OAuth token or request headers.
#[derive(Clone)]
pub struct SabrContext {
    pub video_id: String,
    pub track: TrackInfo,
    pub format: FormatMetadata,
    pub raw_sabr_url: Url,
    pub player_js_url: Url,
    pub ustreamer_config: Bytes,
    pub client_version: String,
    pub auth_mode: AuthMode,
}

impl fmt::Debug for SabrContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SabrContext")
            .field("video_id", &self.video_id)
            .field("track", &self.track)
            .field("format", &self.format)
            .field("raw_sabr_url", &redacted_url(&self.raw_sabr_url))
            .field("player_js_url", &self.player_js_url)
            .field("ustreamer_config_bytes", &self.ustreamer_config.len())
            .field("client_version", &self.client_version)
            .field("auth_mode", &self.auth_mode)
            .finish()
    }
}

#[derive(Clone)]
struct GuestVisitor {
    value: String,
    created: Instant,
}

struct GuestContextCacheEntry {
    key: String,
    created: Instant,
    context: SabrContext,
}

struct SearchResultCacheEntry {
    key: String,
    created: Instant,
    results: Vec<SearchResult>,
}

#[derive(Clone)]
pub struct InnertubeClient {
    http: Client,
    player_http: Client,
    config: ClientConfig,
    auth_store: AuthStore,
    decipher: PlayerDecipher,
    base_url: Url,
    visitors: Arc<Mutex<VecDeque<GuestVisitor>>>,
    visitor_replenishing: Arc<AtomicBool>,
    visitor_last_replenish_ms: Arc<AtomicU64>,
    search_results: Arc<Mutex<VecDeque<SearchResultCacheEntry>>>,
    search_locks: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    guest_contexts: Arc<Mutex<VecDeque<GuestContextCacheEntry>>>,
    guest_context_locks: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    http3: Arc<OnceLock<Option<Arc<Http3Client>>>>,
}

impl InnertubeClient {
    #[must_use]
    pub fn new(http: Client, config: ClientConfig, auth_store: AuthStore) -> Self {
        let decipher = PlayerDecipher::new(http.clone(), config.clone());
        Self::with_player_decipher(http, config, auth_store, decipher)
    }

    pub(crate) fn with_player_decipher(
        http: Client,
        config: ClientConfig,
        auth_store: AuthStore,
        decipher: PlayerDecipher,
    ) -> Self {
        let player_http = decipher.http_client().unwrap_or_else(|| http.clone());
        Self {
            http,
            player_http,
            config,
            auth_store,
            decipher,
            base_url: Url::parse("https://www.youtube.com/").expect("constant base URL is valid"),
            visitors: Arc::new(Mutex::new(VecDeque::new())),
            visitor_replenishing: Arc::new(AtomicBool::new(false)),
            visitor_last_replenish_ms: Arc::new(AtomicU64::new(0)),
            search_results: Arc::new(Mutex::new(VecDeque::new())),
            search_locks: Arc::new(Mutex::new(HashMap::new())),
            guest_contexts: Arc::new(Mutex::new(VecDeque::new())),
            guest_context_locks: Arc::new(Mutex::new(HashMap::new())),
            http3: Arc::new(OnceLock::new()),
        }
    }

    #[must_use]
    pub fn with_base_url(mut self, base_url: Url) -> Self {
        self.base_url = base_url;
        if !self.base_url.path().ends_with('/') {
            self.base_url
                .set_path(&format!("{}/", self.base_url.path()));
        }
        self.http3 = Arc::new(OnceLock::new());
        self.decipher = self.decipher.clone().with_base_url(self.base_url.clone());
        self
    }

    fn http3_client(&self) -> Option<Arc<Http3Client>> {
        if self.base_url.scheme() != "https" {
            return None;
        }
        if std::env::var_os("YTDLM_DISABLE_HTTP3").is_some() {
            return None;
        }
        self.http3
            .get_or_init(|| {
                let host = self.base_url.host_str()?;
                let port = self.base_url.port_or_known_default().unwrap_or(443);
                match Http3Client::new(host, port) {
                    Ok(client) => Some(client),
                    Err(error) => {
                        crate::perf_trace(format_args!("HTTP/3 unavailable: {error}"));
                        None
                    }
                }
            })
            .clone()
    }

    pub(crate) fn with_decipher(mut self, decipher: PlayerDecipher) -> Self {
        self.decipher = decipher;
        self
    }

    pub async fn search_videos(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        let (query, prefixed_limit) = clean_search_query(query);
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        if query.len() > 4_096 {
            return Err(YtdlmError::Input("search query exceeds 4096 bytes".into()));
        }
        let limit = limit.min(prefixed_limit.unwrap_or(limit)).min(20);
        let cache_key = format!("{limit}\0{query}");
        if let Some(results) = self.cached_search_results(&cache_key).await {
            crate::perf_trace(format_args!(
                "search result cache hit {} results",
                results.len()
            ));
            return Ok(results);
        }
        let key_lock = {
            let mut locks = self.search_locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(&cache_key).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(cache_key.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let _guard = key_lock.lock().await;
        if let Some(results) = self.cached_search_results(&cache_key).await {
            crate::perf_trace(format_args!(
                "search result cache hit after waiting {} results",
                results.len()
            ));
            return Ok(results);
        }

        let results = if let Some(visitor) = self.cached_guest_visitor_data_or_disk().await {
            match self.search_request(&query, limit, Some(&visitor)).await? {
                Some(results) => results,
                None => {
                    // The cached visitor may have been rejected by YouTube; refresh once.
                    if let Some(visitor) = self.get_guest_visitor_data(true).await {
                        self.search_request(&query, limit, Some(&visitor))
                            .await?
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                }
            }
        } else {
            // Open a second request only if search needs a visitor.
            let initial = self.search_request(&query, limit, None).await;
            match initial {
                Ok(Some(results)) if !results.is_empty() => results,
                initial => {
                    let visitor = self.get_guest_visitor_data(false).await;
                    if let Some(visitor) = visitor {
                        self.search_request(&query, limit, Some(&visitor))
                            .await?
                            .unwrap_or_default()
                    } else {
                        initial.map(|result| result.unwrap_or_default())?
                    }
                }
            }
        };
        self.insert_search_results(cache_key, results.clone()).await;
        Ok(results)
    }

    async fn cached_search_results(&self, key: &str) -> Option<Vec<SearchResult>> {
        let now = Instant::now();
        let mut entries = self.search_results.lock().await;
        entries.retain(|entry| now.duration_since(entry.created) < SEARCH_RESULT_CACHE_TTL);
        let index = entries.iter().position(|entry| entry.key == key)?;
        let entry = entries.remove(index)?;
        let results = entry.results.clone();
        entries.push_front(entry);
        Some(results)
    }

    async fn insert_search_results(&self, key: String, results: Vec<SearchResult>) {
        let now = Instant::now();
        let mut entries = self.search_results.lock().await;
        entries.retain(|entry| {
            entry.key != key && now.duration_since(entry.created) < SEARCH_RESULT_CACHE_TTL
        });
        entries.push_front(SearchResultCacheEntry {
            key,
            created: now,
            results,
        });
        entries.truncate(SEARCH_RESULT_CACHE_CAPACITY);
    }

    async fn search_request(
        &self,
        query: &str,
        limit: usize,
        visitor: Option<&str>,
    ) -> Result<Option<Vec<SearchResult>>> {
        let started = std::time::Instant::now();
        let mut client = json!({
            "clientName":"TVHTML5",
            "clientVersion":TV_CLIENT_VERSION,
            "hl":"en",
            "gl":"US"
        });
        if let Some(visitor) = visitor {
            client["visitorData"] = Value::String(visitor.to_owned());
        }
        // Restrict the response to videos (params "EgIQAQ%3D%3D"). Without it the
        // TVHTML5 client returns shelves, shorts, playlists and channels, making the
        // response ~10x larger and the server ~200 ms slower to produce.
        let body = json!({
            "context":{"client":client},
            "query":query,
            "params":"EgIQAQ%3D%3D"
        });
        let endpoint = self.endpoint("youtubei/v1/search?prettyPrint=false")?;

        if let Some(http3) = self.http3_client() {
            let payload = serde_json::to_vec(&body)?;
            let mut headers: Vec<(&str, &str)> = vec![
                ("content-type", "application/json"),
                ("x-youtube-client-name", "7"),
                ("x-youtube-client-version", TV_CLIENT_VERSION),
                ("user-agent", TV_USER_AGENT),
                ("accept-encoding", "br"),
            ];
            if let Some(visitor) = visitor {
                headers.push(("x-goog-visitor-id", visitor));
            }
            let path_and_query = match endpoint.query() {
                Some(query) => format!("{}?{query}", endpoint.path()),
                None => endpoint.path().to_owned(),
            };
            let h3_started = std::time::Instant::now();
            match http3.post(&path_and_query, &headers, &payload).await {
                Ok((status, bytes)) => {
                    crate::perf_trace(format_args!(
                        "search HTTP/3 status {status} {} bytes in {:?}",
                        bytes.len(),
                        h3_started.elapsed()
                    ));
                    if !(200..300).contains(&status) {
                        return Ok(None);
                    }
                    return Ok(Some(parse_search_results(&bytes, limit, started)?));
                }
                Err(error) => {
                    crate::perf_trace(format_args!(
                        "search HTTP/3 fallback after {:?}: {error}",
                        h3_started.elapsed()
                    ));
                }
            }
        }

        let mut request = self
            .http
            .post(endpoint)
            .timeout(Duration::from_secs(15))
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-YouTube-Client-Name", "7")
            .header("X-YouTube-Client-Version", TV_CLIENT_VERSION)
            .header(header::USER_AGENT, TV_USER_AGENT);
        if let Some(visitor) = visitor {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        let send_started = std::time::Instant::now();
        let response = request.json(&body).send().await?;
        crate::perf_trace(format_args!(
            "search request setup {:?}; headers {:?} status {} in {:?}",
            send_started.duration_since(started),
            response.version(),
            response.status().as_u16(),
            send_started.elapsed()
        ));
        if !response.status().is_success() {
            return Ok(None);
        }
        let body_started = std::time::Instant::now();
        let bytes = response_bytes(response, SEARCH_RESPONSE_LIMIT).await?;
        crate::perf_trace(format_args!(
            "search body {} bytes in {:?}",
            bytes.len(),
            body_started.elapsed()
        ));
        Ok(Some(parse_search_results(&bytes, limit, started)?))
    }

    pub async fn resolve_context(
        &self,
        target: &str,
        options: &StreamOptions,
    ) -> Result<SabrContext> {
        self.resolve_context_inner(target, options, false).await
    }

    pub(crate) async fn resolve_context_for_media(
        &self,
        target: &str,
        options: &StreamOptions,
    ) -> Result<SabrContext> {
        self.resolve_context_inner(target, options, true).await
    }

    async fn resolve_context_inner(
        &self,
        target: &str,
        options: &StreamOptions,
        prepare_player: bool,
    ) -> Result<SabrContext> {
        let mut options = options.clone();
        if options.format == AudioFormat::ClientDefault {
            options.format = self.config.default_audio_format();
        }
        options.guest |= self.config.force_guest;
        options.speed = Some(crate::normalize_speed(
            options.speed.unwrap_or(self.config.default_speed),
        ));
        if target.len() > 4_096 {
            return Err(YtdlmError::Input("target exceeds 4096 bytes".into()));
        }
        let video_id = match extract_video_id(target) {
            Ok(video_id) => video_id,
            Err(_) => self
                .search_videos(target, 1)
                .await?
                .into_iter()
                .next()
                .map(|result| result.video_id)
                .ok_or_else(|| YtdlmError::Input(format!("no video matched target: {target}")))?,
        };

        // Explicit guest formats can use the short-lived resolved context without
        // looking up the player script again on a repeat request.
        if is_cacheable_guest_format(options.format) {
            return self
                .fetch_guest_context_cached(&video_id, &options, prepare_player)
                .await;
        }

        let player = self.decipher.player_context().await?;

        // Prepare QuickJS while the TV player request is in flight instead of
        // serializing the two waits. The TV request only needs the player URL and
        // signature timestamp; the executable program is needed after the response
        // arrives, when the SABR URL is deciphered.
        let preparation = async {
            if prepare_player {
                self.decipher
                    .prepare_player_program(&player.player_js_url)
                    .await
            } else {
                Ok(())
            }
        };
        let resolution = async {
            let force_guest = options.guest
                || matches!(
                    options.format,
                    AudioFormat::Itag251 | AudioFormat::Itag250 | AudioFormat::Itag249
                );
            let wants_hq = matches!(
                options.format,
                AudioFormat::Itag774 | AudioFormat::BestAudio | AudioFormat::ClientDefault
            );
            let strict_hq = options.format == AudioFormat::Itag774 && options.strict_hq;
            let access_token = if force_guest || !wants_hq {
                None
            } else if let Some(token) = options.access_token.clone() {
                Some(token)
            } else {
                match self.get_valid_tv_access_token().await {
                    Ok(token) => token,
                    Err(error) if strict_hq => return Err(error),
                    Err(_) => None,
                }
            };

            if strict_hq && access_token.is_none() {
                return Err(YtdlmError::Authentication(
                    "itag 774 requires a TV Premium OAuth token".into(),
                ));
            }

            if let Some(token) = access_token.as_ref() {
                match self
                    .fetch_authenticated_context(&video_id, token, &options, &player)
                    .await
                {
                    Ok(Some(context)) => return Ok(context),
                    Ok(None) if strict_hq => {
                        return Err(YtdlmError::Authentication(format!(
                            "video {video_id} has no available itag 774 stream"
                        )));
                    }
                    Err(error) if strict_hq => return Err(error),
                    Ok(None) | Err(_) => {}
                }
            } else if strict_hq {
                return Err(YtdlmError::Authentication(
                    "itag 774 requires a TV Premium OAuth token".into(),
                ));
            }

            self.fetch_guest_context(&video_id, &options, &player).await
        };

        let (context, ()) = tokio::try_join!(resolution, preparation)?;
        Ok(context)
    }

    pub async fn get_valid_tv_access_token(&self) -> Result<Option<SecretString>> {
        if let Some(token) = &self.config.tv_access_token {
            return Ok(Some(token.clone()));
        }
        if let Some(token) = std::env::var_os("YTDLM_TV_TOKEN") {
            let token = token.to_string_lossy().into_owned();
            if !token.is_empty() {
                return Ok(Some(SecretString::new(token.into_boxed_str())));
            }
        }
        let Some(tokens) = self.auth_store.load().await? else {
            return Ok(None);
        };
        let valid_until = tokens
            .expires_at_unix_ms()
            .unwrap_or(u64::MAX)
            .saturating_sub(60_000);
        if valid_until > unix_time_ms() {
            return Ok(Some(tokens.access_token().clone()));
        }
        if tokens.refresh_token().is_none() {
            return Ok(Some(tokens.access_token().clone()));
        }
        self.refresh_tokens(tokens).await.map(Some)
    }

    pub async fn request_device_code(&self) -> Result<DeviceCodeInfo> {
        let device_id = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "client_id": oauth_client_id(),
            "scope":TV_OAUTH_SCOPE,
            "device_id":device_id,
            "device_model":"YtTv"
        });
        let response = self
            .http
            .post(self.endpoint("o/oauth2/device/code")?)
            .timeout(self.config.request_timeout)
            .json(&body)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(YtdlmError::Authentication(
                "device authorization request failed".into(),
            ));
        }
        let data = response_json(response, 1024 * 1024).await?;
        let device_code = string_value(&data, "device_code")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                YtdlmError::Authentication("device authorization response is invalid".into())
            })?;
        Ok(DeviceCodeInfo {
            device_code: SecretString::new(device_code.into_boxed_str()),
            user_code: string_value(&data, "user_code").unwrap_or_default(),
            verification_url: string_value(&data, "verification_url")
                .or_else(|| string_value(&data, "verification_url_complete"))
                .unwrap_or_default(),
            expires_in_sec: json_u64(&data["expires_in"]).unwrap_or(300),
            interval_sec: json_u64(&data["interval"]).unwrap_or(5).max(1),
        })
    }

    pub async fn poll_device_token(
        &self,
        device: &DeviceCodeInfo,
        max_wait: Duration,
    ) -> Result<AuthTokens> {
        let deadline = Instant::now()
            + max_wait
                .min(Duration::from_secs(device.expires_in_sec))
                .min(Duration::from_secs(3_600));
        let mut interval = Duration::from_secs(device.interval_sec);
        loop {
            if Instant::now() >= deadline {
                return Err(YtdlmError::Authentication(
                    "device authorization timed out".into(),
                ));
            }
            tokio::time::sleep(interval.min(deadline.saturating_duration_since(Instant::now())))
                .await;
            let body = json!({
                "client_id":oauth_client_id(),
                "client_secret":oauth_client_secret(),
                "code":device.device_code.expose_secret(),
                "grant_type":"http://oauth.net/grant_type/device/1.0"
            });
            let response = self
                .http
                .post(self.endpoint("o/oauth2/token")?)
                .timeout(self.config.request_timeout)
                .json(&body)
                .send()
                .await?;
            let status_ok = response.status().is_success();
            let data = response_json(response, 1024 * 1024).await?;
            if let Some(access_token) = string_value(&data, "access_token") {
                let refresh_token = string_value(&data, "refresh_token")
                    .map(|token| SecretString::new(token.into_boxed_str()));
                let expires = unix_time_ms().saturating_add(
                    json_u64(&data["expires_in"])
                        .unwrap_or(3_600)
                        .saturating_mul(1_000),
                );
                let tokens = AuthTokens::new(
                    SecretString::new(access_token.into_boxed_str()),
                    refresh_token,
                    Some(expires),
                );
                self.auth_store.save(&tokens).await?;
                return Ok(tokens);
            }
            match string_value(&data, "error").as_deref() {
                Some("authorization_pending") => {}
                Some("slow_down") => interval += Duration::from_secs(5),
                Some(_) => {
                    return Err(YtdlmError::Authentication(
                        "device authorization was rejected".into(),
                    ));
                }
                None if !status_ok => {
                    return Err(YtdlmError::Authentication(
                        "device token response was invalid".into(),
                    ));
                }
                None => {}
            }
        }
    }

    pub async fn logout(&self) -> Result<()> {
        self.auth_store.clear().await
    }

    async fn fetch_authenticated_context(
        &self,
        video_id: &str,
        token: &SecretString,
        options: &StreamOptions,
        player: &PlayerContext,
    ) -> Result<Option<SabrContext>> {
        let response = self
            .fetch_tv_player(
                video_id,
                false,
                Some(token),
                None,
                player.signature_timestamp,
            )
            .await?;
        let status = string_value(&response["playabilityStatus"], "status").unwrap_or_default();
        if status != "OK" {
            let reason = string_value(&response["playabilityStatus"], "reason").unwrap_or(status);
            return Err(YtdlmError::Authentication(format!(
                "authenticated TV playback was rejected: {reason}"
            )));
        }
        self.context_from_response(
            video_id,
            &response,
            options,
            AuthMode::Authenticated,
            Some(774),
            player,
            self.fetch_oembed(video_id),
        )
        .await
    }

    async fn fetch_guest_context_cached(
        &self,
        video_id: &str,
        options: &StreamOptions,
        prepare_player: bool,
    ) -> Result<SabrContext> {
        let key = guest_context_cache_key(video_id, options);
        if let Some(context) = self.cached_guest_context(&key).await {
            if prepare_player {
                self.decipher
                    .prepare_player_program(&context.player_js_url)
                    .await?;
            }
            return Ok(context);
        }

        // Requests for different videos can resolve concurrently. A weak lock map keeps
        // completed keys from accumulating for the lifetime of a long-running server.
        let key_lock = {
            let mut locks = self.guest_context_locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(key.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let _guard = key_lock.lock().await;

        // A peer may have filled the cache while this task waited for its per-key lock.
        if let Some(context) = self.cached_guest_context(&key).await {
            if prepare_player {
                self.decipher
                    .prepare_player_program(&context.player_js_url)
                    .await?;
            }
            return Ok(context);
        }

        // Share discovery so the TV request can proceed during QuickJS setup.
        let player = tokio::sync::OnceCell::new();
        let discover = || self.decipher.player_context();
        let (context, ()) = tokio::try_join!(
            async {
                let started = std::time::Instant::now();
                let (player, visitor) = tokio::join!(
                    async {
                        let phase = std::time::Instant::now();
                        let result = player.get_or_try_init(discover).await;
                        crate::perf_trace(format_args!(
                            "player context ready {:?} success {}",
                            phase.elapsed(),
                            result.is_ok()
                        ));
                        result
                    },
                    async {
                        let phase = std::time::Instant::now();
                        let result = self
                            .get_guest_visitor_data_with_client(false, &self.player_http)
                            .await;
                        crate::perf_trace(format_args!(
                            "guest visitor ready {:?} cached-or-found {}",
                            phase.elapsed(),
                            result.is_some()
                        ));
                        result
                    }
                );
                let player = player?;
                crate::perf_trace(format_args!(
                    "player and visitor ready {:?}",
                    started.elapsed()
                ));
                self.fetch_guest_context_with_visitor(video_id, options, player, visitor)
                    .await
            },
            async {
                if prepare_player {
                    let started = std::time::Instant::now();
                    let context = player.get_or_try_init(discover).await?;
                    let context_ready = started.elapsed();
                    let prepare_started = std::time::Instant::now();
                    self.decipher
                        .prepare_player_program(&context.player_js_url)
                        .await?;
                    crate::perf_trace(format_args!(
                        "player preparation context {:?}, program {:?}",
                        context_ready,
                        prepare_started.elapsed()
                    ));
                }
                Ok(())
            }
        )?;
        self.insert_guest_context(key, context.clone()).await;
        Ok(context)
    }

    async fn cached_guest_context(&self, key: &str) -> Option<SabrContext> {
        let now = Instant::now();
        let mut entries = self.guest_contexts.lock().await;
        entries.retain(|entry| now.duration_since(entry.created) < GUEST_CONTEXT_CACHE_TTL);
        let index = entries.iter().position(|entry| entry.key == key)?;
        let entry = entries.remove(index)?;
        let context = entry.context.clone();
        entries.push_front(entry);
        Some(context)
    }

    async fn insert_guest_context(&self, key: String, context: SabrContext) {
        let now = Instant::now();
        let mut entries = self.guest_contexts.lock().await;
        entries.retain(|entry| {
            entry.key != key && now.duration_since(entry.created) < GUEST_CONTEXT_CACHE_TTL
        });
        entries.push_front(GuestContextCacheEntry {
            key,
            created: now,
            context,
        });
        entries.truncate(GUEST_CONTEXT_CACHE_CAPACITY);
    }

    async fn fetch_guest_context(
        &self,
        video_id: &str,
        options: &StreamOptions,
        player: &PlayerContext,
    ) -> Result<SabrContext> {
        let visitor = self
            .get_guest_visitor_data_with_client(false, &self.player_http)
            .await;
        self.fetch_guest_context_with_visitor(video_id, options, player, visitor)
            .await
    }

    async fn fetch_guest_context_with_visitor(
        &self,
        video_id: &str,
        options: &StreamOptions,
        player: &PlayerContext,
        visitor: Option<String>,
    ) -> Result<SabrContext> {
        let response = self.fetch_guest_player(video_id, player, visitor);
        let metadata = self.fetch_oembed(video_id);
        tokio::pin!(response, metadata);

        // Start the public metadata lookup alongside playback on YouTube. If
        // the player includes full metadata, cancel any unfinished lookup.
        let (response, prefetched) = if self.base_url.as_str() == "https://www.youtube.com/" {
            tokio::select! {
                response = &mut response => (response?, None),
                metadata = &mut metadata => (response.await?, Some(metadata)),
            }
        } else {
            (response.await?, None)
        };
        let fallback = async {
            match prefetched {
                Some(value) => value,
                None => metadata.await,
            }
        };
        self.context_from_response(
            video_id,
            &response,
            options,
            AuthMode::Guest,
            None,
            player,
            fallback,
        )
        .await?
        .ok_or_else(|| {
            YtdlmError::Protocol(format!("no supported guest audio format for {video_id}"))
        })
    }

    async fn fetch_guest_player(
        &self,
        video_id: &str,
        player: &PlayerContext,
        visitor: Option<String>,
    ) -> Result<Value> {
        let mut response = self
            .fetch_tv_player(
                video_id,
                true,
                None,
                visitor.as_deref(),
                player.signature_timestamp,
            )
            .await?;
        let mut status = string_value(&response["playabilityStatus"], "status").unwrap_or_default();
        if status != "OK" || !response["streamingData"].is_object() {
            let visitor = self
                .get_guest_visitor_data_with_client(true, &self.player_http)
                .await;
            response = self
                .fetch_tv_player(
                    video_id,
                    true,
                    None,
                    visitor.as_deref(),
                    player.signature_timestamp,
                )
                .await?;
            status = string_value(&response["playabilityStatus"], "status").unwrap_or_default();
        }
        if status != "OK" {
            let reason = string_value(&response["playabilityStatus"], "reason").unwrap_or(status);
            return Err(YtdlmError::Protocol(format!(
                "guest TV playback failed for {video_id}: {reason}"
            )));
        }
        Ok(response)
    }

    async fn context_from_response(
        &self,
        video_id: &str,
        response: &Value,
        options: &StreamOptions,
        auth_mode: AuthMode,
        required_itag: Option<u32>,
        player: &PlayerContext,
        metadata: impl std::future::Future<Output = Option<Value>>,
    ) -> Result<Option<SabrContext>> {
        let formats = response["streamingData"]["adaptiveFormats"]
            .as_array()
            .ok_or_else(|| {
                YtdlmError::Protocol("TV player response has no adaptive formats".into())
            })?;
        let format_value = select_audio_format(formats, required_itag);
        let Some(format_value) = format_value else {
            return Ok(None);
        };
        let itag = json_u64(&format_value["itag"])
            .and_then(|itag| u32::try_from(itag).ok())
            .ok_or_else(|| YtdlmError::Protocol("audio format has an invalid itag".into()))?;
        let sabr_url = string_value(&response["streamingData"], "serverAbrStreamingUrl")
            .ok_or_else(|| YtdlmError::Protocol("TV player response has no SABR URL".into()))?;
        let raw_sabr_url = Url::parse(&sabr_url)?;
        if raw_sabr_url.scheme() != "https"
            || !raw_sabr_url
                .host_str()
                .is_some_and(|host| host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
            || raw_sabr_url.path() != "/videoplayback"
            || raw_sabr_url.query().is_none()
            || !raw_sabr_url.username().is_empty()
            || raw_sabr_url.password().is_some()
            || raw_sabr_url.port().is_some()
            || raw_sabr_url.fragment().is_some()
        {
            return Err(YtdlmError::Protocol(
                "TV player returned an untrusted SABR URL".into(),
            ));
        }
        let player_js_url = string_value(&response["assets"], "js")
            .or_else(|| string_value(&response["playerConfig"]["assets"], "js"))
            .and_then(|candidate| self.base_url.join(&candidate).ok())
            .unwrap_or_else(|| player.player_js_url.clone());
        if player_js_url.scheme() != "https"
            && !(player_js_url.scheme() == "http"
                && player_js_url.host_str().is_some_and(|host| {
                    host == "localhost"
                        || host
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|address| address.is_loopback())
                }))
            || !player_js_url.host_str().is_some_and(|host| {
                host == "youtube.com"
                    || host.ends_with(".youtube.com")
                    || host == "localhost"
                    || host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|address| address.is_loopback())
            })
            || !player_js_url.username().is_empty()
            || player_js_url.password().is_some()
        {
            return Err(YtdlmError::Protocol(
                "TV player returned an untrusted player URL".into(),
            ));
        }
        let ustreamer_config = find_ustreamer_config(response)?;
        let details = &response["videoDetails"];
        let mut title = string_value(details, "title").unwrap_or_default();
        let mut author = string_value(details, "author").unwrap_or_default();
        let mut thumbnail = last_thumbnail(details);
        if title.is_empty() || author.is_empty() {
            let started = std::time::Instant::now();
            let oembed = metadata.await;
            crate::perf_trace(format_args!("oEmbed {:?}", started.elapsed()));
            if let Some(oembed) = oembed {
                if title.is_empty() {
                    title = string_value(&oembed, "title").unwrap_or_default();
                }
                if author.is_empty() {
                    author = string_value(&oembed, "author_name").unwrap_or_default();
                }
                if thumbnail.is_none() {
                    thumbnail = string_value(&oembed, "thumbnail_url");
                }
            }
        }
        if title.is_empty() {
            title = "YouTube Audio".into();
        }
        let format_duration_ms = json_u64(&format_value["approxDurationMs"]).unwrap_or(0);
        let duration_sec = json_u64(&details["lengthSeconds"])
            .filter(|seconds| *seconds > 0)
            .unwrap_or_else(|| (format_duration_ms as f64 / 1_000.0).round() as u64);
        let duration_ms = if format_duration_ms > 0 {
            format_duration_ms
        } else {
            duration_sec.saturating_mul(1_000)
        };
        let speed = normalize_speed(options.speed.unwrap_or(self.config.default_speed));
        let mime_type = string_value(&format_value, "mimeType")
            .unwrap_or_else(|| "audio/webm; codecs=opus".into());
        let bitrate = json_u64(&format_value["averageBitrate"])
            .or_else(|| json_u64(&format_value["bitrate"]))
            .unwrap_or(if itag == 774 { 256_000 } else { 135_000 });
        let sample_rate = json_u64(&format_value["audioSampleRate"])
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(48_000);
        let channels = json_u64(&format_value["audioChannels"])
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(2);
        let filename = crate::sanitize_filename(&title, &author, itag);
        let track = TrackInfo {
            video_id: video_id.to_owned(),
            url: format!("https://www.youtube.com/watch?v={video_id}"),
            title,
            author,
            duration_sec,
            duration_ms,
            effective_duration_ms: (duration_ms as f64 / speed).round() as u64,
            itag,
            is_guest: auth_mode == AuthMode::Guest,
            mode: if auth_mode == AuthMode::Guest {
                "TV_GUEST_SABR_251".into()
            } else {
                "TV_PREMIUM_SABR_774".into()
            },
            mime_type: mime_type.clone(),
            bitrate,
            sample_rate,
            channels,
            speed,
            preserve_pitch: options.preserve_pitch,
            atempo_filter: crate::build_speed_filter(speed, options.preserve_pitch),
            filename,
            thumbnail,
        };
        let format = FormatMetadata {
            itag,
            mime_type,
            bitrate,
            content_length: json_u64(&format_value["contentLength"]).unwrap_or(0),
            sample_rate,
            channels,
            last_modified: string_value(&format_value, "lastModified")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
            xtags: string_value(&format_value, "xtags"),
        };
        Ok(Some(SabrContext {
            video_id: video_id.to_owned(),
            track,
            format,
            raw_sabr_url,
            player_js_url,
            ustreamer_config,
            client_version: TV_CLIENT_VERSION.into(),
            auth_mode,
        }))
    }

    async fn fetch_tv_player(
        &self,
        video_id: &str,
        guest: bool,
        token: Option<&SecretString>,
        visitor: Option<&str>,
        signature_timestamp: u32,
    ) -> Result<Value> {
        let mut client = json!({
            "clientName":"TVHTML5",
            "clientVersion":TV_CLIENT_VERSION,
            "hl":"vi",
            "gl":"VN",
            "deviceMake":"Samsung",
            "deviceModel":"SmartTV",
            "deviceCategory":"TV",
            "clientFormFactor":"LARGE_FORM_FACTOR"
        });
        if guest {
            if let Some(visitor) = visitor {
                client["visitorData"] = Value::String(visitor.to_owned());
            }
        }
        let body = json!({
            "context":{
                "client":client,
                "user":{"lockedSafetyMode":false,"audioQuality":"AUDIO_QUALITY_HIGH"},
                "request":{"useSsl":true,"internalExperimentFlags":[
                    {"key":"tv_high_quality_audio","value":"true"},
                    {"key":"html5_audio_quality","value":"high"}
                ]}
            },
            "videoId":video_id,
            "contentCheckOk":true,
            "racyCheckOk":true,
            "playbackContext":{"contentPlaybackContext":{
                "signatureTimestamp":signature_timestamp,
                "audioQualityPreference":"AUDIO_QUALITY_HIGH",
                "html5Preference":"HTML5_PREF_WANTS"
            }}
        });
        let endpoint = self.endpoint("youtubei/v1/player?prettyPrint=false")?;
        // Keep the TV player request on HTTP/2: fetching it over HTTP/3 makes
        // YouTube return a serverAbrStreamingUrl pinned to a slower googlevideo
        // edge, which slows down the subsequent SABR stream and download.
        let mut request = self
            .player_http
            .post(endpoint)
            .timeout(self.config.request_timeout)
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-YouTube-Client-Name", "7")
            .header("X-YouTube-Client-Version", TV_CLIENT_VERSION)
            .header(header::ORIGIN, "https://www.youtube.com")
            .header(header::USER_AGENT, TV_USER_AGENT);
        if guest {
            if let Some(visitor) = visitor {
                request = request.header("X-Goog-Visitor-Id", visitor);
            }
        } else if let Some(token) = token {
            request = request.bearer_auth(token.expose_secret());
        }
        let started = std::time::Instant::now();
        let response = request.json(&body).send().await?;
        crate::perf_trace(format_args!(
            "TV headers {:?} {:?}",
            response.version(),
            started.elapsed()
        ));
        if !response.status().is_success() {
            return Err(YtdlmError::Server(format!(
                "InnerTube TV player returned HTTP {}",
                response.status().as_u16()
            )));
        }
        let result = response_json(response, PLAYER_RESPONSE_LIMIT).await;
        crate::perf_trace(format_args!("TV body and JSON {:?}", started.elapsed()));
        result
    }

    async fn fetch_oembed(&self, video_id: &str) -> Option<Value> {
        let mut endpoint = self.endpoint("oembed").ok()?;
        endpoint.query_pairs_mut().append_pair(
            "url",
            &format!("https://www.youtube.com/watch?v={video_id}"),
        );
        endpoint.query_pairs_mut().append_pair("format", "json");
        // YouTube's oEmbed endpoint shares the player origin. Keep the
        // established HTTP connection when the player omits metadata.
        let http = if self.base_url.as_str() == "https://www.youtube.com/" {
            &self.player_http
        } else {
            &self.http
        };
        let response = http
            .get(endpoint)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        response_json(response, 1024 * 1024).await.ok()
    }

    /// Returns a cached anonymous visitor identifier, refreshing the pool when requested.
    pub async fn get_guest_visitor_data(&self, force_refresh: bool) -> Option<String> {
        self.get_guest_visitor_data_with_client(force_refresh, &self.http)
            .await
    }

    async fn get_guest_visitor_data_with_client(
        &self,
        force_refresh: bool,
        http: &Client,
    ) -> Option<String> {
        let started = std::time::Instant::now();
        let cached = if force_refresh {
            None
        } else {
            self.cached_guest_visitor_data().await
        };
        if cached.is_some() {
            crate::perf_trace(format_args!(
                "guest visitor memory cache {:?}",
                started.elapsed()
            ));
            self.schedule_guest_replenishment();
            return cached;
        }
        let use_disk = self.base_url.as_str() == "https://www.youtube.com/";
        if use_disk {
            if force_refresh {
                self.decipher.invalidate_guest_visitor().await;
            } else if let Some(visitor) = self.decipher.read_guest_visitor().await {
                crate::perf_trace(format_args!(
                    "guest visitor disk cache {:?}",
                    started.elapsed()
                ));
                return Some(visitor);
            }
        }
        let endpoint = self.endpoint("sw.js_data").ok()?;
        let visitor = fetch_guest_visitor_from(http, endpoint).await;
        crate::perf_trace(format_args!(
            "guest visitor request {:?} success {}",
            started.elapsed(),
            visitor.is_some()
        ));
        if let Some(visitor) = &visitor {
            self.insert_guest_visitor(visitor.clone()).await;
            if use_disk {
                self.decipher.write_guest_visitor(visitor).await;
            }
        }
        // Replenish only on reuse so one-shot commands do not fill a pool.
        visitor
    }

    async fn cached_guest_visitor_data_or_disk(&self) -> Option<String> {
        if let Some(visitor) = self.cached_guest_visitor_data().await {
            return Some(visitor);
        }
        if self.base_url.as_str() == "https://www.youtube.com/"
            && let Some(visitor) = self.decipher.read_guest_visitor().await
        {
            crate::perf_trace(format_args!("search using disk guest visitor"));
            self.insert_guest_visitor(visitor.clone()).await;
            return Some(visitor);
        }
        None
    }

    async fn cached_guest_visitor_data(&self) -> Option<String> {
        let mut visitors = self.visitors.lock().await;
        visitors.retain(|visitor| visitor.created.elapsed() < VISITOR_TTL);
        let visitor = visitors.pop_front()?;
        let value = visitor.value.clone();
        visitors.push_back(visitor);
        Some(value)
    }

    /// Warms one anonymous visitor identifier without starting background pool replenishment.
    pub(crate) async fn prewarm_guest_visitor(&self) {
        {
            let mut visitors = self.visitors.lock().await;
            visitors.retain(|visitor| visitor.created.elapsed() < VISITOR_TTL);
            if !visitors.is_empty() {
                return;
            }
        }

        let Some(endpoint) = self.endpoint("sw.js_data").ok() else {
            return;
        };
        if let Some(visitor) = fetch_guest_visitor_from(&self.player_http, endpoint).await {
            self.insert_guest_visitor(visitor).await;
        }
    }

    /// Warms the HTTP/3 and pooled HTTP/2 search transports so the first search skips connection setup.
    pub(crate) async fn prewarm_search_connection(&self) {
        let h3 = self.http3_client();
        let h3_prewarm = async {
            if let Some(client) = h3 {
                // A cheap GET both opens the QUIC connection and absorbs the first-request
                // setup cost (control streams, flow-control credit) before the real search.
                let warm = async {
                    if let Ok(endpoint) = self.endpoint("generate_204") {
                        let path_and_query = match endpoint.query() {
                            Some(query) => format!("{}?{query}", endpoint.path()),
                            None => endpoint.path().to_owned(),
                        };
                        let headers = [("user-agent", TV_USER_AGENT), ("accept-encoding", "br")];
                        let _ = client.get(&path_and_query, &headers).await;
                    }
                };
                let _ = tokio::time::timeout(Duration::from_millis(1_500), warm).await;
            }
        };
        let h2_prewarm = async {
            let Ok(endpoint) = self.endpoint("generate_204") else {
                return;
            };
            let request = self
                .http
                .get(endpoint)
                .timeout(Duration::from_secs(5))
                .send();
            if let Ok(response) = request.await {
                let _ = response.bytes().await;
            }
        };
        tokio::join!(h3_prewarm, h2_prewarm);
    }

    async fn insert_guest_visitor(&self, value: String) -> bool {
        let cap = self.config.guest_pool_size.clamp(1, VISITOR_POOL_MAX);
        let mut visitors = self.visitors.lock().await;
        visitors.retain(|visitor| visitor.created.elapsed() < VISITOR_TTL);
        if visitors.iter().any(|visitor| visitor.value == value) {
            return false;
        }
        visitors.push_back(GuestVisitor {
            value,
            created: Instant::now(),
        });
        while visitors.len() > cap {
            let _expired = visitors.pop_front();
        }
        true
    }

    fn schedule_guest_replenishment(&self) {
        let cap = self.config.guest_pool_size.clamp(1, VISITOR_POOL_MAX);
        let now = unix_time_ms();
        let last = self.visitor_last_replenish_ms.load(Ordering::Acquire);
        if cap <= 1
            || now.saturating_sub(last) < 15_000
            || self
                .visitor_last_replenish_ms
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            || self.visitor_replenishing.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let visitors = Arc::clone(&self.visitors);
        let replenishing = Arc::clone(&self.visitor_replenishing);
        let http = self.http.clone();
        let endpoint = self.endpoint("sw.js_data").ok();
        tokio::spawn(async move {
            let Some(endpoint) = endpoint else {
                replenishing.store(false, Ordering::Release);
                return;
            };
            let target = cap.min(VISITOR_POOL_TARGET);
            loop {
                {
                    let mut pool = visitors.lock().await;
                    pool.retain(|visitor| visitor.created.elapsed() < VISITOR_TTL);
                    if pool.len() >= target {
                        break;
                    }
                }
                let Some(value) = fetch_guest_visitor_from(&http, endpoint.clone()).await else {
                    break;
                };
                let mut pool = visitors.lock().await;
                if pool.iter().any(|visitor| visitor.value == value) {
                    break;
                }
                pool.push_back(GuestVisitor {
                    value,
                    created: Instant::now(),
                });
                while pool.len() > cap {
                    let _expired = pool.pop_front();
                }
            }
            replenishing.store(false, Ordering::Release);
        });
    }

    async fn refresh_tokens(&self, existing: AuthTokens) -> Result<SecretString> {
        let refresh_token = existing
            .refresh_token()
            .ok_or_else(|| YtdlmError::Authentication("TV refresh token is missing".into()))?;
        let body = json!({
            "client_id":oauth_client_id(),
            "client_secret":oauth_client_secret(),
            "refresh_token":refresh_token.expose_secret(),
            "grant_type":"refresh_token"
        });
        let response = self
            .http
            .post(self.endpoint("o/oauth2/token")?)
            .timeout(self.config.request_timeout)
            .json(&body)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(YtdlmError::Authentication(
                "TV access token refresh failed".into(),
            ));
        }
        let data = response_json(response, 1024 * 1024).await?;
        let access = string_value(&data, "access_token")
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                YtdlmError::Authentication("TV access token refresh was rejected".into())
            })?;
        let next_refresh = string_value(&data, "refresh_token")
            .map(|token| SecretString::new(token.into_boxed_str()))
            .or_else(|| existing.refresh_token().cloned());
        let tokens = AuthTokens::new(
            SecretString::new(access.clone().into_boxed_str()),
            next_refresh,
            Some(
                unix_time_ms().saturating_add(
                    json_u64(&data["expires_in"])
                        .unwrap_or(3_600)
                        .saturating_mul(1_000),
                ),
            ),
        );
        self.auth_store.save(&tokens).await?;
        Ok(tokens.access_token().clone())
    }

    fn endpoint(&self, path: &str) -> Result<Url> {
        self.base_url.join(path).map_err(Into::into)
    }
}

async fn fetch_guest_visitor_from(http: &Client, endpoint: Url) -> Option<String> {
    let response = http
        .get(endpoint)
        .timeout(Duration::from_secs(8))
        .header(header::USER_AGENT, TV_USER_AGENT)
        .header(header::CACHE_CONTROL, "no-cache")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response_bytes(response, 1024 * 1024).await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(
        VISITOR_PATTERN
            .get_or_init(|| {
                regex::Regex::new(r"Cg[st][a-zA-Z0-9_-]+").expect("static regex is valid")
            })
            .find(&text)?
            .as_str()
            .to_owned(),
    )
}

pub struct DeviceCodeInfo {
    device_code: SecretString,
    pub user_code: String,
    pub verification_url: String,
    pub expires_in_sec: u64,
    pub interval_sec: u64,
}

impl fmt::Debug for DeviceCodeInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceCodeInfo")
            .field("device_code", &"[REDACTED]")
            .field("user_code", &"[REDACTED]")
            .field("verification_url", &self.verification_url)
            .field("expires_in_sec", &self.expires_in_sec)
            .field("interval_sec", &self.interval_sec)
            .finish()
    }
}

fn redacted_url(url: &Url) -> String {
    format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.path()
    )
}

fn oauth_client_id() -> String {
    std::env::var("YTDLM_OAUTH_CLIENT_ID").unwrap_or_else(|_| TV_OAUTH_CLIENT_ID.into())
}

fn oauth_client_secret() -> String {
    std::env::var("YTDLM_OAUTH_CLIENT_SECRET").unwrap_or_else(|_| TV_OAUTH_CLIENT_SECRET.into())
}

fn clean_search_query(input: &str) -> (String, Option<usize>) {
    let input = input.trim();
    let lower = input.to_ascii_lowercase();
    if let Some(colon) = lower.find(':') {
        let prefix = &lower[..colon];
        if let Some(count) = prefix.strip_prefix("ytsearch") {
            let limit = if count.is_empty() {
                None
            } else {
                count.parse::<usize>().ok().map(|value| value.clamp(1, 20))
            };
            return (input[colon + 1..].trim().to_owned(), limit);
        }
    }
    (input.to_owned(), None)
}

fn parse_search_results(
    bytes: &[u8],
    limit: usize,
    started: std::time::Instant,
) -> Result<Vec<SearchResult>> {
    let parse_started = std::time::Instant::now();
    let data: Value = serde_json::from_slice(bytes)?;
    crate::perf_trace(format_args!(
        "search JSON parse {:?}",
        parse_started.elapsed()
    ));
    let collect_started = std::time::Instant::now();
    let mut results = Vec::new();
    collect_tv_search_results(&data["contents"], limit, &mut results);
    if results.is_empty() {
        collect_search_results(&data["contents"], limit, &mut results);
    }
    crate::perf_trace(format_args!(
        "search collect {} results in {:?}; total {:?}",
        results.len(),
        collect_started.elapsed(),
        started.elapsed()
    ));
    Ok(results)
}

fn collect_tv_search_results(value: &Value, limit: usize, results: &mut Vec<SearchResult>) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        if results.len() >= limit {
            return;
        }
        if let Some(lockup) = value.get("lockupViewModel")
            && let Some(result) = parse_tv_lockup(lockup)
        {
            results.push(result);
            continue;
        }
        match value {
            Value::Object(map) => {
                for child in map.values().rev() {
                    if child.is_object() || child.is_array() {
                        pending.push(child);
                    }
                }
            }
            Value::Array(items) => {
                for child in items.iter().rev() {
                    if child.is_object() || child.is_array() {
                        pending.push(child);
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_tv_lockup(lockup: &Value) -> Option<SearchResult> {
    if let Some(content_type) = string_value(lockup, "contentType")
        && content_type != "LOCKUP_CONTENT_TYPE_VIDEO"
    {
        return None;
    }
    let video_id = string_value(lockup, "contentId").and_then(|id| extract_video_id(&id).ok())?;
    let metadata = &lockup["metadata"]["lockupMetadataViewModel"];
    let title = renderer_title(&metadata["title"])
        .or_else(|| string_value(&metadata["title"], "content"))
        .unwrap_or_else(|| "Unknown Title".into());
    let author = metadata["metadata"]["contentMetadataViewModel"]["metadataRows"]
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row["metadataParts"].as_array())
        .and_then(|parts| parts.first())
        .and_then(|part| string_value(&part["text"], "content"))
        .unwrap_or_default();
    let thumbnail_view = &lockup["contentImage"]["thumbnailViewModel"];
    let duration_text = thumbnail_view["overlays"].as_array().and_then(|overlays| {
        overlays.iter().find_map(|overlay| {
            overlay["thumbnailBottomOverlayViewModel"]["badges"]
                .as_array()
                .and_then(|badges| {
                    badges
                        .iter()
                        .find_map(|badge| string_value(&badge["thumbnailBadgeViewModel"], "text"))
                })
        })
    });
    let duration_sec = duration_text
        .as_deref()
        .and_then(parse_duration_text)
        .unwrap_or(0);
    let thumbnail = thumbnail_view["image"]["sources"]
        .as_array()
        .and_then(|sources| sources.last())
        .and_then(|source| string_value(source, "url"));
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    Some(SearchResult {
        video_id,
        url,
        title,
        author,
        duration_text,
        duration_sec,
        thumbnail,
        description: None,
    })
}

fn collect_search_results(value: &Value, limit: usize, results: &mut Vec<SearchResult>) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        if results.len() >= limit {
            return;
        }
        if let Some(renderer) = value.get("videoRenderer") {
            if let Some(video_id) =
                string_value(renderer, "videoId").and_then(|id| extract_video_id(&id).ok())
            {
                let title =
                    renderer_title(&renderer["title"]).unwrap_or_else(|| "Unknown Title".into());
                let author = renderer_title(&renderer["ownerText"])
                    .or_else(|| renderer_title(&renderer["longBylineText"]))
                    .unwrap_or_default();
                let duration_text = renderer_title(&renderer["lengthText"]);
                let duration_sec = duration_text
                    .as_deref()
                    .and_then(parse_duration_text)
                    .unwrap_or(0);
                let thumbnail = renderer["thumbnail"]["thumbnails"]
                    .as_array()
                    .and_then(|thumbnails| thumbnails.last())
                    .and_then(|thumbnail| string_value(thumbnail, "url"));
                let url = format!("https://www.youtube.com/watch?v={video_id}");
                results.push(SearchResult {
                    video_id,
                    url,
                    title,
                    author,
                    duration_text,
                    duration_sec,
                    thumbnail,
                    description: None,
                });
                continue;
            }
        }
        match value {
            Value::Array(items) => pending.extend(items.iter().rev()),
            Value::Object(fields) => pending.extend(fields.values().rev()),
            _ => {}
        }
    }
}

fn renderer_title(value: &Value) -> Option<String> {
    if let Some(simple) = string_value(value, "simpleText") {
        return Some(simple);
    }
    value["runs"].as_array().map(|runs| {
        runs.iter()
            .filter_map(|run| string_value(run, "text"))
            .collect::<String>()
    })
}

fn parse_duration_text(duration: &str) -> Option<u64> {
    duration.split(':').try_fold(0_u64, |seconds, segment| {
        seconds
            .checked_mul(60)?
            .checked_add(segment.parse::<u64>().ok()?)
    })
}

fn select_audio_format<'a>(formats: &'a [Value], required_itag: Option<u32>) -> Option<&'a Value> {
    let audio = |format: &&Value| {
        string_value(format, "mimeType")
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("audio/"))
    };
    if let Some(itag) = required_itag.filter(|itag| *itag == 774) {
        return formats
            .iter()
            .filter(audio)
            .find(|format| json_u64(&format["itag"]) == Some(u64::from(itag)));
    }
    let is_itag = |format: &&Value, itag: u64| json_u64(&format["itag"]) == Some(itag);
    let no_drc =
        |format: &&Value| !string_value(format, "xtags").is_some_and(|tags| tags.contains("drc"));
    formats
        .iter()
        .filter(audio)
        .filter(no_drc)
        .find(|format| is_itag(format, 251) && format["audioTrack"]["audioIsDefault"] != false)
        .or_else(|| {
            formats
                .iter()
                .filter(audio)
                .filter(no_drc)
                .find(|format| is_itag(format, 251))
        })
        .or_else(|| {
            formats
                .iter()
                .filter(audio)
                .find(|format| is_itag(format, 251))
        })
        .or_else(|| {
            formats
                .iter()
                .filter(audio)
                .filter(no_drc)
                .find(|format| is_itag(format, 250))
        })
        .or_else(|| {
            formats
                .iter()
                .filter(audio)
                .find(|format| is_itag(format, 250))
        })
        .or_else(|| {
            formats
                .iter()
                .filter(audio)
                .find(|format| is_itag(format, 249))
        })
}

#[cfg(test)]
mod parity_tests {
    use super::select_audio_format;
    use serde_json::json;

    #[test]
    fn guest_itag_251_falls_back_to_250_then_249() {
        let formats = vec![
            json!({"itag":250,"mimeType":"audio/webm; codecs=opus"}),
            json!({"itag":249,"mimeType":"audio/webm; codecs=opus"}),
        ];

        assert_eq!(
            select_audio_format(&formats, Some(251)).and_then(|format| format["itag"].as_u64()),
            Some(250)
        );
    }
}

#[cfg(test)]
mod performance_tests {
    use std::net::SocketAddr;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        Json, Router,
        extract::{ConnectInfo, State},
        http::StatusCode,
        routing::{get, post},
    };
    use serde_json::{Value, json};

    use super::*;

    #[derive(Clone, Default)]
    struct PeerLog(Arc<Mutex<Vec<SocketAddr>>>);

    fn record_peer(log: &PeerLog, peer: SocketAddr) {
        log.0.lock().unwrap().push(peer);
    }

    async fn iframe_api_handler(
        State(log): State<PeerLog>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ) -> &'static str {
        record_peer(&log, peer);
        "no player hash in fixture"
    }

    async fn player_script_handler(
        State(log): State<PeerLog>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ) -> &'static str {
        record_peer(&log, peer);
        "var _yt_player = {}; signatureTimestamp: 123;"
    }

    async fn bare_iframe_api_handler() -> &'static str {
        "no player hash in fixture"
    }

    async fn bare_player_script_handler() -> &'static str {
        "var _yt_player = {}; signatureTimestamp: 123;"
    }

    async fn visitor_handler(State(calls): State<Arc<AtomicUsize>>) -> &'static str {
        calls.fetch_add(1, Ordering::SeqCst);
        "CgtFixtureGuestVisitor"
    }

    async fn counted_player_handler(State(calls): State<Arc<AtomicUsize>>) -> Json<Value> {
        calls.fetch_add(1, Ordering::SeqCst);
        player_handler().await
    }

    async fn pool_player_handler(
        State(log): State<PeerLog>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ) -> (StatusCode, Json<Value>) {
        record_peer(&log, peer);
        (StatusCode::OK, Json(json!({})))
    }

    async fn player_handler() -> Json<Value> {
        Json(json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "adaptiveFormats": [{
                    "itag": 251,
                    "mimeType": "audio/webm; codecs=opus",
                    "averageBitrate": 135000,
                    "audioSampleRate": "48000",
                    "audioChannels": 2,
                    "approxDurationMs": "60000"
                }],
                "serverAbrStreamingUrl": "https://r1.googlevideo.com/videoplayback?fixture=1",
                "ustreamerConfig": "AQID"
            },
            "videoDetails": {
                "title": "Fixture title",
                "author": "Fixture author",
                "lengthSeconds": "60"
            }
        }))
    }

    async fn oembed_handler(State(calls): State<Arc<AtomicUsize>>) -> Json<Value> {
        calls.fetch_add(1, Ordering::SeqCst);
        Json(json!({
            "title": "Fallback title",
            "author_name": "Fallback author",
            "thumbnail_url": "https://example.com/thumbnail.jpg"
        }))
    }

    #[tokio::test]
    async fn complete_player_metadata_does_not_wait_for_oembed() {
        let oembed_calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/youtubei/v1/player", post(player_handler))
            .route("/oembed", get(oembed_handler))
            .with_state(Arc::clone(&oembed_calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let config = ClientConfig::default();
        let http = Client::new();
        let decipher = PlayerDecipher::new(http.clone(), config.clone());
        let client = InnertubeClient::with_player_decipher(
            http,
            config,
            AuthStore::new(std::env::temp_dir().join("ytdlm-no-oembed-test-auth.json")),
            decipher,
        )
        .with_base_url(Url::parse(&format!("http://{address}/")).unwrap());
        let player = PlayerContext {
            player_js_url: Url::parse("https://www.youtube.com/base.js").unwrap(),
            signature_timestamp: 123,
        };

        let context = client
            .fetch_guest_context("abcdefghijk", &StreamOptions::default(), &player)
            .await
            .unwrap();

        assert_eq!(context.track.title, "Fixture title");
        assert_eq!(context.track.author, "Fixture author");
        assert_eq!(oembed_calls.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn player_warmup_and_tv_request_share_the_same_connection_pool() {
        let peers = PeerLog::default();
        let app = Router::new()
            .route("/iframe_api", get(iframe_api_handler))
            .route(
                "/s/player/5203c085/player_ias.vflset/en_US/base.js",
                get(player_script_handler),
            )
            .route("/youtubei/v1/player", post(pool_player_handler))
            .with_state(peers.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });

        let config = ClientConfig::default();
        let http = Client::new();
        let temp = tempfile::tempdir().unwrap();
        let decipher =
            PlayerDecipher::new(http.clone(), config.clone()).with_cache_dir(temp.path());
        let client = InnertubeClient::with_player_decipher(
            http,
            config,
            AuthStore::new(temp.path().join("auth.json")),
            decipher,
        )
        .with_base_url(Url::parse(&format!("http://{address}/")).unwrap());

        let player = client.decipher.player_context().await.unwrap();
        client
            .fetch_tv_player("abcdefghijk", true, None, None, player.signature_timestamp)
            .await
            .unwrap();

        let peers = peers.0.lock().unwrap();
        assert_eq!(peers.len(), 3);
        assert!(peers.iter().all(|peer| *peer == peers[0]));
        drop(peers);
        server.abort();
    }

    #[tokio::test]
    async fn simultaneous_explicit_guest_requests_share_one_context_resolution() {
        let player_calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/iframe_api", get(bare_iframe_api_handler))
            .route(
                "/s/player/5203c085/player_ias.vflset/en_US/base.js",
                get(bare_player_script_handler),
            )
            .route("/youtubei/v1/player", post(counted_player_handler))
            .with_state(Arc::clone(&player_calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let config = ClientConfig::default();
        let http = Client::new();
        let temp = tempfile::tempdir().unwrap();
        let decipher =
            PlayerDecipher::new(http.clone(), config.clone()).with_cache_dir(temp.path());
        let client = InnertubeClient::with_player_decipher(
            http,
            config,
            AuthStore::new(temp.path().join("auth.json")),
            decipher,
        )
        .with_base_url(Url::parse(&format!("http://{address}/")).unwrap());
        client.decipher.player_context().await.unwrap();
        player_calls.store(0, Ordering::SeqCst);

        let options = StreamOptions {
            format: AudioFormat::Itag251,
            guest: true,
            ..StreamOptions::default()
        };
        let (first, second) = tokio::join!(
            client.resolve_context("abcdefghijk", &options),
            client.resolve_context("abcdefghijk", &options),
        );

        assert_eq!(first.unwrap().track.title, "Fixture title");
        assert_eq!(second.unwrap().track.title, "Fixture title");
        assert_eq!(player_calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn prewarm_seeds_guest_visitor_without_replenishing_the_pool() {
        let visitor_calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/sw.js_data", get(visitor_handler))
            .with_state(Arc::clone(&visitor_calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut config = ClientConfig::default();
        config.guest_pool_size = 1;
        let http = Client::new();
        let temp = tempfile::tempdir().unwrap();
        let decipher = PlayerDecipher::new(http.clone(), config.clone());
        let client = InnertubeClient::with_player_decipher(
            http,
            config,
            AuthStore::new(temp.path().join("auth.json")),
            decipher,
        )
        .with_base_url(Url::parse(&format!("http://{address}/")).unwrap());

        client.prewarm_guest_visitor().await;

        assert_eq!(visitor_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            client.get_guest_visitor_data(false).await.as_deref(),
            Some("CgtFixtureGuestVisitor")
        );
        assert_eq!(visitor_calls.load(Ordering::SeqCst), 1);
        server.abort();
    }
}

fn is_cacheable_guest_format(format: AudioFormat) -> bool {
    matches!(
        format,
        AudioFormat::Itag251 | AudioFormat::Itag250 | AudioFormat::Itag249
    )
}

fn guest_context_cache_key(video_id: &str, options: &StreamOptions) -> String {
    let itag = options.format.itag().unwrap_or_default();
    let speed = normalize_speed(options.speed.unwrap_or(1.0));
    format!("{video_id}:{itag}:{speed:.2}:{}", options.preserve_pitch)
}

fn find_ustreamer_config(response: &Value) -> Result<Bytes> {
    let config = string_value(&response["streamingData"], "ustreamerConfig").or_else(|| {
        string_value(
            &response["playerConfig"]["mediaCommonConfig"]["mediaUstreamerRequestConfig"],
            "videoPlaybackUstreamerConfig",
        )
    });
    let config = config
        .ok_or_else(|| YtdlmError::Protocol("TV player response has no ustreamer config".into()))?;
    let decoded = general_purpose::STANDARD
        .decode(&config)
        .or_else(|_| general_purpose::STANDARD_NO_PAD.decode(&config))
        .or_else(|_| general_purpose::URL_SAFE.decode(&config))
        .or_else(|_| general_purpose::URL_SAFE_NO_PAD.decode(&config))
        .map_err(|_| {
            YtdlmError::Protocol("TV player returned an invalid ustreamer config".into())
        })?;
    if decoded.is_empty() {
        return Err(YtdlmError::Protocol(
            "TV player returned an empty ustreamer config".into(),
        ));
    }
    Ok(Bytes::from(decoded))
}

fn last_thumbnail(details: &Value) -> Option<String> {
    details["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|thumbnails| thumbnails.last())
        .and_then(|thumbnail| string_value(thumbnail, "url"))
}

fn string_value(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(|value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

fn json_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

async fn response_json(response: Response, max_bytes: usize) -> Result<Value> {
    let bytes = response_bytes(response, max_bytes).await?;
    serde_json::from_slice(&bytes).map_err(Into::into)
}

async fn response_bytes(response: Response, max_bytes: usize) -> Result<Bytes> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(YtdlmError::Protocol(
            "HTTP response exceeds the size limit".into(),
        ));
    }
    let mut stream = response.bytes_stream();
    let mut output = BytesMut::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if output
            .len()
            .checked_add(chunk.len())
            .is_none_or(|length| length > max_bytes)
        {
            return Err(YtdlmError::Protocol(
                "HTTP response exceeds the size limit".into(),
            ));
        }
        output.extend_from_slice(&chunk);
    }
    Ok(output.freeze())
}
