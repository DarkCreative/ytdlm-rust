use std::{fmt, future::Future, io, net::SocketAddr, pin::Pin, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

mod shared_stream;

#[cfg(test)]
mod route_tests;

use crate::{
    AudioFormat, ContinuousAudioEvent, ContinuousAudioStream, Result, SpeedMode, StreamOptions,
    TrackInfo, VecTrackProvider, YtdlmClient, YtdlmError, parse_speed_checked,
};

#[derive(Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub api_key: Option<SecretString>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: std::env::var("YTDLM_HOST")
                .ok()
                .filter(|host| !host.is_empty())
                .unwrap_or_else(|| "127.0.0.1".to_owned()),
            port: std::env::var("YTDLM_PORT")
                .ok()
                .and_then(|port| port.parse().ok())
                .unwrap_or(8787),
            api_key: std::env::var("YTDLM_API_KEY")
                .ok()
                .filter(|value| !value.is_empty())
                .map(SecretString::from),
        }
    }
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

pub struct ServerHandle {
    address: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<std::io::Result<()>>>,
}

type BoxAudioStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send + 'static>>;
type AudioOpenFuture =
    Pin<Box<dyn Future<Output = Result<(TrackInfo, BoxAudioStream)>> + Send + 'static>>;
type AudioStreamOpener =
    Arc<dyn Fn(String, StreamOptions) -> AudioOpenFuture + Send + Sync + 'static>;

#[derive(Clone)]
struct ServerState {
    client: YtdlmClient,
    shared_streams: shared_stream::SharedStreamRegistry,
    audio_opener: AudioStreamOpener,
}

impl fmt::Debug for ServerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerHandle")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl ServerHandle {
    pub const fn local_addr(&self) -> SocketAddr {
        self.address
    }

    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.map_err(|error| {
                YtdlmError::Server(format!("HTTP server task failed: {error}"))
            })??;
        }
        Ok(())
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub async fn start_server(client: YtdlmClient, config: ServerConfig) -> Result<ServerHandle> {
    let addresses = tokio::net::lookup_host((config.host.as_str(), config.port))
        .await
        .map_err(|error| {
            YtdlmError::Server(format!(
                "could not resolve HTTP server host {}: {error}",
                config.host
            ))
        })?;
    let mut listener = None;
    let mut bind_error = None;
    for address in addresses {
        match TcpListener::bind(address).await {
            Ok(bound) => {
                listener = Some(bound);
                break;
            }
            Err(error) => bind_error = Some(error),
        }
    }
    let listener = listener.ok_or_else(|| {
        let cause = bind_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "host resolved to no addresses".to_owned());
        YtdlmError::Server(format!(
            "could not bind HTTP server at {}:{}: {cause}",
            config.host, config.port
        ))
    })?;
    let address = listener.local_addr().map_err(|error| {
        YtdlmError::Server(format!("could not read HTTP server address: {error}"))
    })?;
    let client = client.with_server_url(format!("http://{address}"));
    let app = server_router(client, config);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });
    Ok(ServerHandle {
        address,
        shutdown: Some(shutdown_tx),
        task: Some(task),
    })
}

pub fn server_router(client: YtdlmClient, config: ServerConfig) -> Router {
    let audio_opener = client_audio_opener(client.clone());
    server_router_with_state(
        ServerState {
            client,
            shared_streams: shared_stream::SharedStreamRegistry::new(),
            audio_opener,
        },
        config,
    )
}

fn server_router_with_state(state: ServerState, config: ServerConfig) -> Router {
    let api_key = config.api_key;
    Router::new()
        .route("/", get(health))
        .route("/health", get(health))
        .route("/search", get(search))
        .route("/info", get(info))
        .route("/stream", get(stream).head(head_stream))
        .fallback(not_found)
        .with_state(state)
        .layer(middleware::from_fn_with_state(api_key, api_key_middleware))
}

fn client_audio_opener(client: YtdlmClient) -> AudioStreamOpener {
    Arc::new(move |target, options| {
        let client = client.clone();
        Box::pin(async move {
            let audio = client.stream_audio(&target, options).await?;
            let info = audio.info.clone();
            let stream: BoxAudioStream = Box::pin(audio);
            Ok((info, stream))
        })
    })
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error":"not found"}))).into_response()
}

async fn api_key_middleware(
    State(expected): State<Option<SecretString>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if request.method() == Method::OPTIONS {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        apply_cors_headers(&mut response, expected.is_some());
        return response;
    }
    let Some(expected) = expected else {
        let mut response = next.run(request).await;
        apply_cors_headers(&mut response, false);
        return response;
    };
    let supplied = request
        .headers()
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| {
                    value
                        .get(..7)
                        .filter(|prefix| prefix.eq_ignore_ascii_case("bearer "))
                        .map(|_| &value[7..])
                })
        });
    if supplied.is_some_and(|supplied| constant_time_equal(expected.expose_secret(), supplied)) {
        let mut response = next.run(request).await;
        apply_cors_headers(&mut response, true);
        response
    } else {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        )
            .into_response();
        apply_cors_headers(&mut response, true);
        response
    }
}

fn apply_cors_headers(response: &mut Response, has_api_key: bool) {
    // Without an API key, other websites must not be able to read responses.
    let origin = std::env::var("YTDLM_CORS_ORIGIN")
        .ok()
        .and_then(|value| HeaderValue::from_str(&value).ok())
        .or_else(|| has_api_key.then(|| HeaderValue::from_static("*")));
    if let Some(origin) = origin {
        response
            .headers_mut()
            .insert("access-control-allow-origin", origin);
    }
    response.headers_mut().insert(
        "access-control-allow-methods",
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    response.headers_mut().insert(
        "access-control-allow-headers",
        HeaderValue::from_static("Content-Type, Authorization, X-API-Key"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
}

fn constant_time_equal(expected: &str, supplied: &str) -> bool {
    let expected = Sha256::digest(expected.as_bytes());
    let supplied = Sha256::digest(supplied.as_bytes());
    expected[..].ct_eq(&supplied[..]).unwrap_u8() == 1
}

async fn health() -> Json<Value> {
    Json(health_payload())
}

fn health_payload() -> Value {
    json!({
        "status":"ok",
        "ok":true,
        "service":"ytdlm",
        "version":env!("CARGO_PKG_VERSION"),
        "endpoints":[
            "/stream?v=<id_or_url>&speed=1.0",
            "/info?v=<id_or_url>",
            "/search?q=<query>"
        ]
    })
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
    query: Option<String>,
    limit: Option<usize>,
}

impl SearchQuery {
    fn text(&self) -> String {
        self.q
            .as_deref()
            .filter(|value| !value.is_empty())
            .or(self.query.as_deref())
            .unwrap_or_default()
            .to_owned()
    }

    fn limit(&self) -> usize {
        self.limit.unwrap_or(5).clamp(1, 20)
    }
}

async fn search(
    State(state): State<ServerState>,
    Query(query): Query<SearchQuery>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let limit = query.limit();
    let query_text = query.text();
    if query_text.trim().is_empty() {
        return Err(ApiError::bad_request("missing search query"));
    }
    let results = state
        .client
        .search_videos(&query_text, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(search_payload(&query_text, results)))
}

fn search_payload(query: &str, results: Vec<crate::SearchResult>) -> Value {
    json!({"query":query,"results":results})
}

#[derive(Deserialize)]
struct PlaybackQuery {
    v: Option<String>,
    url: Option<String>,
    format: Option<String>,
    itag: Option<String>,
    speed: Option<String>,
    rate: Option<String>,
    guest: Option<String>,
    #[serde(rename = "preservePitch")]
    preserve_pitch: Option<String>,
    tape: Option<String>,
}

impl PlaybackQuery {
    fn target(&self) -> &str {
        self.v
            .as_deref()
            .filter(|value| !value.is_empty())
            .or(self.url.as_deref())
            .unwrap_or_default()
    }

    fn format(&self) -> Option<&str> {
        self.format
            .as_deref()
            .filter(|value| !value.is_empty())
            .or(self.itag.as_deref())
    }

    fn speed(&self) -> Option<&str> {
        self.speed
            .as_deref()
            .filter(|value| !value.is_empty())
            .or(self.rate.as_deref())
    }

    fn options(
        &self,
        start_time_ms: u64,
        loop_track: bool,
        speed_mode: Option<&str>,
    ) -> std::result::Result<StreamOptions, ApiError> {
        parse_options(
            self.format(),
            self.speed(),
            self.guest.as_deref(),
            start_time_ms,
            loop_track,
            self.preserve_pitch.as_deref(),
            self.tape.as_deref(),
            speed_mode,
        )
    }
}

#[derive(Deserialize)]
struct InfoQuery {
    #[serde(flatten)]
    playback: PlaybackQuery,
}

async fn info(
    State(state): State<ServerState>,
    Query(query): Query<InfoQuery>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let options = query.playback.options(0, false, None)?;
    let track = state
        .client
        .get_info_with_options(query.playback.target(), options)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(info_payload(&state.client, &track)?))
}

fn info_payload(client: &YtdlmClient, track: &TrackInfo) -> std::result::Result<Value, ApiError> {
    let mut payload = serde_json::to_value(track).map_err(|_| ApiError::internal())?;
    payload["streamUrl"] = Value::String(info_stream_url(client, track));
    Ok(payload)
}

#[derive(Deserialize)]
struct StreamQuery {
    #[serde(flatten)]
    playback: PlaybackQuery,
    start: Option<u64>,
    #[serde(rename = "startTimeMs")]
    start_time_ms: Option<u64>,
    #[serde(rename = "loop")]
    loop_track: Option<String>,
    #[serde(rename = "speedMode")]
    speed_mode: Option<String>,
}

impl StreamQuery {
    fn start_time_ms(&self) -> u64 {
        self.start.or(self.start_time_ms).unwrap_or(0)
    }

    fn loop_value(&self, playlist_default: bool) -> bool {
        self.loop_track
            .as_deref()
            .map(|value| parse_query_bool(Some(value), false))
            .unwrap_or(playlist_default)
    }
}

async fn stream(
    State(state): State<ServerState>,
    Query(query): Query<StreamQuery>,
) -> std::result::Result<Response, ApiError> {
    let target = query.playback.target();
    if target.trim().is_empty() {
        return Err(ApiError::bad_request("missing video target"));
    }
    let requested_loop = query.loop_value(false);
    let start_time_ms = query.start_time_ms();
    let mut options =
        query
            .playback
            .options(start_time_ms, requested_loop, query.speed_mode.as_deref())?;
    state.client.apply_client_defaults(&mut options);

    if let Some(targets) = split_track_targets(target) {
        let loop_playlist = query.loop_value(false);
        options.loop_track = false;
        let mut stream = state
            .client
            .stream_continuous(
                Arc::new(VecTrackProvider::new(targets, loop_playlist)),
                options,
            )
            .await
            .map_err(ApiError::from)?;
        let info = first_track_info(&mut stream).await?;
        let body = Body::from_stream(continuous_audio_bytes(stream));
        Ok(audio_response(info, body))
    } else {
        if let Some(key) = shared_stream::SharedStreamKey::from_options(target, &options) {
            let opener = Arc::clone(&state.audio_opener);
            let target = target.to_owned();
            let options = options.clone();
            let subscription = state
                .shared_streams
                .subscribe(key, move || async move {
                    let (info, source) = opener(target, options).await.map_err(|error| {
                        let safe_error = ApiError::from(error);
                        shared_stream::SharedStreamError::Open {
                            status: safe_error.status,
                            message: safe_error.message,
                        }
                    })?;
                    let source = source.map(|item| {
                        item.map_err(|error| io::Error::other(safe_stream_error(&error)))
                    });
                    Ok((info, source))
                })
                .await
                .map_err(ApiError::from)?;
            let body = Body::from_stream(subscription.stream);
            Ok(audio_response(subscription.info, body))
        } else {
            let audio = state
                .client
                .stream_audio(target, options)
                .await
                .map_err(ApiError::from)?;
            let info = audio.info.clone();
            let body = Body::from_stream(
                audio.map(|item| item.map_err(|error| io::Error::other(safe_stream_error(&error)))),
            );
            Ok(audio_response(info, body))
        }
    }
}

async fn head_stream(
    State(state): State<ServerState>,
    Query(query): Query<StreamQuery>,
) -> std::result::Result<Response, ApiError> {
    let target = query.playback.target();
    if target.trim().is_empty() {
        return Err(ApiError::bad_request("missing video target"));
    }
    let first_target = split_track_targets(target)
        .and_then(|targets| targets.into_iter().next())
        .unwrap_or_else(|| target.to_owned());
    let options =
        query
            .playback
            .options(query.start_time_ms(), false, query.speed_mode.as_deref())?;
    let info = state
        .client
        .get_info_with_options(&first_target, options)
        .await
        .map_err(ApiError::from)?;
    Ok(audio_response(info, Body::empty()))
}

fn audio_response(info: TrackInfo, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    for (name, value) in audio_headers(&info).iter() {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    if let Ok(value) = HeaderValue::from_str(&urlencoding::encode(&info.title)) {
        response.headers_mut().insert("x-ytdlm-title", value);
    }
    response
}

fn audio_headers(info: &TrackInfo) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("audio/webm; codecs=\"opus\""),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_header(&mut headers, "x-video-id", &info.video_id);
    insert_header(&mut headers, "x-audio-itag", &info.itag.to_string());
    insert_header(&mut headers, "x-audio-mode", &info.mode);
    insert_header(&mut headers, "x-duration-ms", &info.duration_ms.to_string());
    insert_header(
        &mut headers,
        "x-effective-duration-ms",
        &info.effective_duration_ms.to_string(),
    );
    insert_header(&mut headers, "x-audio-bitrate", &info.bitrate.to_string());
    insert_header(&mut headers, "x-audio-speed", &info.speed.to_string());
    insert_header(
        &mut headers,
        "x-audio-preserve-pitch",
        if info.preserve_pitch { "true" } else { "false" },
    );
    insert_header(&mut headers, "x-audio-atempo-filter", &info.atempo_filter);
    insert_header(&mut headers, "x-ytdlm-video-id", &info.video_id);
    headers
}

fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

fn info_stream_url(client: &YtdlmClient, info: &TrackInfo) -> String {
    let mut url = format!(
        "{}/stream?v={}&itag={}",
        client.server_url,
        urlencoding::encode(&info.video_id),
        info.itag
    );
    if (info.speed - 1.0).abs() > f64::EPSILON {
        url.push_str(&format!("&speed={}", info.speed));
    }
    if !info.preserve_pitch {
        url.push_str("&preservePitch=0");
    }
    url
}

fn split_track_targets(target: &str) -> Option<Vec<String>> {
    let is_http_url = target
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || target
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"));
    if is_http_url {
        return None;
    }
    let targets: Vec<_> = target
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    (targets.len() > 1).then_some(targets)
}

async fn first_track_info(
    stream: &mut ContinuousAudioStream,
) -> std::result::Result<TrackInfo, ApiError> {
    while let Some(event) = stream.next().await {
        let Ok(event) = event else {
            continue;
        };
        match event {
            ContinuousAudioEvent::TrackStart { info } => return Ok(info),
            ContinuousAudioEvent::TrackError { .. }
            | ContinuousAudioEvent::Progress { .. }
            | ContinuousAudioEvent::Audio(_)
            | ContinuousAudioEvent::TrackEnd { .. } => {}
        }
    }
    Err(ApiError::bad_gateway("audio stream ended before metadata"))
}

fn continuous_audio_bytes(
    stream: ContinuousAudioStream,
) -> impl futures_util::Stream<Item = io::Result<bytes::Bytes>> + Send + 'static {
    continuous_audio_bytes_from_events(stream)
}

fn continuous_audio_bytes_from_events<S>(
    events: S,
) -> impl futures_util::Stream<Item = io::Result<bytes::Bytes>> + Send + 'static
where
    S: futures_util::Stream<Item = Result<ContinuousAudioEvent>> + Send + 'static,
{
    stream::unfold(Box::pin(events), |mut stream| async move {
        loop {
            match stream.next().await {
                Some(Ok(ContinuousAudioEvent::Audio(bytes))) => {
                    return Some((Ok(bytes), stream));
                }
                Some(Ok(ContinuousAudioEvent::TrackError { .. })) | Some(Err(_)) => {}
                Some(Ok(ContinuousAudioEvent::TrackStart { .. }))
                | Some(Ok(ContinuousAudioEvent::Progress { .. }))
                | Some(Ok(ContinuousAudioEvent::TrackEnd { .. })) => {}
                None => return None,
            }
        }
    })
}

fn parse_options(
    format: Option<&str>,
    speed: Option<&str>,
    guest: Option<&str>,
    start_time_ms: u64,
    loop_track: bool,
    preserve_pitch: Option<&str>,
    tape: Option<&str>,
    speed_mode: Option<&str>,
) -> std::result::Result<StreamOptions, ApiError> {
    let format = match format.unwrap_or("bestaudio").to_ascii_lowercase().as_str() {
        "251" => AudioFormat::Itag251,
        "250" => AudioFormat::Itag250,
        "249" => AudioFormat::Itag249,
        "774" => AudioFormat::Itag774,
        "bestaudio" | "auto" => AudioFormat::BestAudio,
        _ => {
            return Err(ApiError::bad_request(
                "format must be 249, 250, 251, 774, or bestaudio",
            ));
        }
    };
    let speed = speed
        .map(parse_speed_checked)
        .transpose()
        .map_err(|_| ApiError::bad_request("speed must be between 0.10 and 4.00"))?
        .map(crate::normalize_speed);
    let speed_mode = match speed_mode.unwrap_or("auto").to_ascii_lowercase().as_str() {
        "auto" => SpeedMode::Auto,
        "ffmpeg" => SpeedMode::Ffmpeg,
        "container" => SpeedMode::Container,
        _ => {
            return Err(ApiError::bad_request(
                "speedMode must be auto, ffmpeg, or container",
            ));
        }
    };
    Ok(StreamOptions {
        format,
        guest: parse_guest(guest),
        start_time_ms,
        loop_track,
        speed,
        preserve_pitch: parse_preserve_pitch(preserve_pitch, tape),
        speed_mode,
        ..StreamOptions::default()
    })
}

fn parse_query_bool(value: Option<&str>, default: bool) -> bool {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("1" | "true") => true,
        Some("0" | "false") => false,
        _ => default,
    }
}

fn parse_guest(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        !value.eq_ignore_ascii_case("0") && !value.eq_ignore_ascii_case("false")
    })
}

fn parse_preserve_pitch(preserve_pitch: Option<&str>, tape: Option<&str>) -> bool {
    if parse_query_bool(tape, false) {
        false
    } else {
        parse_query_bool(preserve_pitch, true)
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: &'static str,
}

impl ApiError {
    fn bad_request(message: &'static str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message,
        }
    }

    fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "internal server error",
        }
    }

    fn bad_gateway(message: &'static str) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            message,
        }
    }
}

impl From<YtdlmError> for ApiError {
    fn from(error: YtdlmError) -> Self {
        let (status, message) = match error {
            YtdlmError::Input(_) | YtdlmError::Url(_) => {
                (StatusCode::BAD_REQUEST, "invalid request")
            }
            YtdlmError::Authentication(_) => (StatusCode::UNAUTHORIZED, "authentication failed"),
            YtdlmError::Network(_) | YtdlmError::Server(_) => {
                (StatusCode::BAD_GATEWAY, "upstream request failed")
            }
            YtdlmError::Filesystem(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "filesystem operation failed",
            ),
            YtdlmError::Protocol(_)
            | YtdlmError::Decipher(_)
            | YtdlmError::Media(_)
            | YtdlmError::Json(_) => (
                StatusCode::BAD_GATEWAY,
                "YouTube response could not be processed",
            ),
        };
        Self { status, message }
    }
}

impl From<shared_stream::SharedStreamError> for ApiError {
    fn from(error: shared_stream::SharedStreamError) -> Self {
        match error {
            shared_stream::SharedStreamError::Spool(_) => Self::internal(),
            shared_stream::SharedStreamError::Open { status, message } => Self { status, message },
            shared_stream::SharedStreamError::MissingMetadata => {
                Self::bad_gateway("audio stream ended before metadata")
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error":self.message}))).into_response()
    }
}

fn safe_stream_error(error: &YtdlmError) -> &'static str {
    match error {
        YtdlmError::Input(_) | YtdlmError::Url(_) => "invalid request",
        YtdlmError::Authentication(_) => "authentication failed",
        YtdlmError::Network(_) | YtdlmError::Server(_) => "upstream request failed",
        YtdlmError::Filesystem(_) => "filesystem operation failed",
        YtdlmError::Protocol(_)
        | YtdlmError::Decipher(_)
        | YtdlmError::Media(_)
        | YtdlmError::Json(_) => "YouTube response could not be processed",
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::SearchResult;

    fn track() -> crate::TrackInfo {
        crate::TrackInfo {
            video_id: "abcdefghijk".into(),
            url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
            title: "Song".into(),
            author: "Artist".into(),
            duration_sec: 12,
            duration_ms: 12_000,
            effective_duration_ms: 8_000,
            itag: 251,
            mime_type: "audio/webm; codecs=opus".into(),
            bitrate: 135_000,
            sample_rate: 48_000,
            channels: 2,
            is_guest: true,
            mode: "TV_GUEST_SABR_251".into(),
            speed: 1.5,
            preserve_pitch: false,
            atempo_filter: "asetrate=72000,aresample=48000".into(),
            filename: "Artist - Song.opus".into(),
            thumbnail: None,
        }
    }

    #[test]
    fn legacy_boolean_values_match_the_gateway_contract() {
        assert_eq!(parse_query_bool(Some("1"), false), true);
        assert_eq!(parse_query_bool(Some("0"), true), false);
        assert_eq!(parse_query_bool(Some("true"), false), true);
        assert_eq!(parse_query_bool(Some("false"), true), false);
        assert_eq!(parse_preserve_pitch(None, Some("1")), false);
        assert_eq!(parse_preserve_pitch(None, Some("0")), true);
        assert_eq!(parse_preserve_pitch(Some("false"), None), false);
        assert_eq!(parse_preserve_pitch(Some("0"), None), false);
    }

    #[test]
    fn playback_query_accepts_the_legacy_aliases_and_boolean_values() {
        let uri: axum::http::Uri = "/stream?url=first&itag=774&rate=1.25&guest=1&startTimeMs=500&loop=1&tape=1&speedMode=container"
            .parse()
            .unwrap();
        let Query(query) = Query::<StreamQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(query.playback.target(), "first");
        assert_eq!(query.start_time_ms(), 500);
        assert!(query.loop_value(false));
        let options = query
            .playback
            .options(
                query.start_time_ms(),
                query.loop_value(false),
                query.speed_mode.as_deref(),
            )
            .unwrap();
        assert_eq!(options.format, AudioFormat::Itag774);
        assert_eq!(options.speed, Some(1.25));
        assert!(options.guest);
        assert!(!options.preserve_pitch);
        assert_eq!(options.speed_mode, SpeedMode::Container);
        assert!(options.loop_track);

        let uri: axum::http::Uri = "/stream?v=&url=second&format=&itag=774&speed=&rate=1.25&guest="
            .parse()
            .unwrap();
        let Query(query) = Query::<PlaybackQuery>::try_from_uri(&uri).unwrap();
        let options = query.options(0, false, None).unwrap();
        assert_eq!(query.target(), "second");
        assert_eq!(options.format, AudioFormat::Itag774);
        assert_eq!(options.speed, Some(1.25));
        assert!(options.guest);
    }

    #[test]
    fn playback_query_without_format_uses_automatic_selection() {
        let uri: axum::http::Uri = "/stream?v=abcdefghijk".parse().unwrap();
        let Query(query) = Query::<PlaybackQuery>::try_from_uri(&uri).unwrap();
        let options = query.options(0, false, None).unwrap();

        assert_eq!(options.format, AudioFormat::BestAudio);
        assert_eq!(options.speed, None);
        assert!(!options.guest);
    }

    #[test]
    fn search_query_alias_and_limits_match_the_gateway() {
        let uri: axum::http::Uri = "/search?q=&query=artist&limit=0".parse().unwrap();
        let Query(query) = Query::<SearchQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(query.text(), "artist");
        assert_eq!(query.limit(), 1);

        let uri: axum::http::Uri = "/search?q=artist&limit=25".parse().unwrap();
        let Query(query) = Query::<SearchQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(query.limit(), 20);
    }

    #[test]
    fn comma_separated_targets_are_used_only_for_non_url_lists() {
        assert_eq!(
            split_track_targets("first, second"),
            Some(vec!["first".to_owned(), "second".to_owned()])
        );
        assert_eq!(split_track_targets("first"), None);
        assert_eq!(split_track_targets("HTTPS://example.test/a,b"), None);
        assert_eq!(
            split_track_targets("first, ,second"),
            Some(vec!["first".to_owned(), "second".to_owned()])
        );

        let playlist_uri: axum::http::Uri = "/stream?v=first,second".parse().unwrap();
        let Query(playlist) = Query::<StreamQuery>::try_from_uri(&playlist_uri).unwrap();
        assert!(!playlist.loop_value(false));
        assert!(playlist.loop_value(true));
    }

    #[test]
    fn health_payload_keeps_rust_status_and_adds_legacy_fields() {
        let health = health_payload();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["ok"], true);
        assert_eq!(health["service"], "ytdlm");
        assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
        assert!(health["endpoints"].as_array().unwrap().len() >= 3);
    }

    #[test]
    fn search_payload_matches_the_existing_gateway_shape() {
        let payload = search_payload(
            "artist song",
            vec![SearchResult {
                video_id: "abcdefghijk".into(),
                url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
                title: "Song".into(),
                author: "Artist".into(),
                duration_text: Some("0:12".into()),
                duration_sec: 12,
                thumbnail: None,
                description: None,
            }],
        );
        assert_eq!(payload["query"], "artist song");
        assert_eq!(payload["results"][0]["videoId"], "abcdefghijk");
        assert!(payload["results"].is_array());
    }

    #[test]
    fn stream_headers_include_the_original_metadata_contract() {
        let headers = audio_headers(&track());
        assert_eq!(headers[header::CONTENT_TYPE], "audio/webm; codecs=\"opus\"");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["x-video-id"], "abcdefghijk");
        assert_eq!(headers["x-audio-itag"], "251");
        assert_eq!(headers["x-audio-mode"], "TV_GUEST_SABR_251");
        assert_eq!(headers["x-duration-ms"], "12000");
        assert_eq!(headers["x-effective-duration-ms"], "8000");
        assert_eq!(headers["x-audio-bitrate"], "135000");
        assert_eq!(headers["x-audio-speed"], "1.5");
        assert_eq!(headers["x-audio-preserve-pitch"], "false");
        assert_eq!(
            headers["x-audio-atempo-filter"],
            "asetrate=72000,aresample=48000"
        );
    }

    #[test]
    fn info_stream_url_uses_resolved_format_speed_and_pitch_mode() {
        let client = YtdlmClient::default().with_server_url("http://127.0.0.1:9000");
        assert_eq!(
            info_stream_url(&client, &track()),
            "http://127.0.0.1:9000/stream?v=abcdefghijk&itag=251&speed=1.5&preservePitch=0"
        );
    }

    #[test]
    fn info_payload_includes_legacy_metadata_and_stream_url() {
        let client = YtdlmClient::default().with_server_url("http://127.0.0.1:9000");
        let payload = info_payload(&client, &track()).unwrap();
        assert_eq!(payload["videoId"], "abcdefghijk");
        assert_eq!(
            payload["url"],
            "https://www.youtube.com/watch?v=abcdefghijk"
        );
        assert_eq!(payload["durationSec"], 12);
        assert_eq!(payload["mimeType"], "audio/webm; codecs=opus");
        assert_eq!(payload["bitrate"], 135_000);
        assert_eq!(payload["sampleRate"], 48_000);
        assert_eq!(payload["channels"], 2);
        assert_eq!(
            payload["streamUrl"],
            "http://127.0.0.1:9000/stream?v=abcdefghijk&itag=251&speed=1.5&preservePitch=0"
        );
    }

    #[tokio::test]
    async fn continuous_gateway_adapter_emits_audio_and_skips_lifecycle_events() {
        let events = stream::iter(vec![
            Ok(ContinuousAudioEvent::TrackStart { info: track() }),
            Ok(ContinuousAudioEvent::Audio(bytes::Bytes::from_static(b"a"))),
            Ok(ContinuousAudioEvent::TrackEnd {
                video_id: "abcdefghijk".into(),
            }),
            Ok(ContinuousAudioEvent::Audio(bytes::Bytes::from_static(b"b"))),
        ]);
        let actual: Vec<_> = continuous_audio_bytes_from_events(events)
            .map(|item| item.unwrap())
            .collect()
            .await;
        assert_eq!(
            actual,
            vec![
                bytes::Bytes::from_static(b"a"),
                bytes::Bytes::from_static(b"b")
            ]
        );
    }
}
