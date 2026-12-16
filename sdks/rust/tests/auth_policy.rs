use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router, extract::State, http::HeaderMap, http::StatusCode, routing::get, routing::post,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use url::Url;
use ytdlm_rs::{AudioFormat, AuthStore, ClientConfig, InnertubeClient, StreamOptions, YtdlmError};

#[derive(Clone)]
struct MockState {
    authenticated_calls: Arc<AtomicUsize>,
    guest_calls: Arc<AtomicUsize>,
    allow_hq: Arc<std::sync::atomic::AtomicBool>,
    last_player_request: Arc<Mutex<Option<Value>>>,
}

async fn player(
    State(state): State<MockState>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> (StatusCode, Json<Value>) {
    *state.last_player_request.lock().unwrap() = Some(request);
    let authenticated = headers.contains_key("authorization");
    if authenticated {
        state.authenticated_calls.fetch_add(1, Ordering::Relaxed);
        if !state.allow_hq.load(Ordering::Relaxed) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error":"token rejected"})),
            );
        }
    } else {
        state.guest_calls.fetch_add(1, Ordering::Relaxed);
    }
    let itag = if authenticated { 774 } else { 251 };
    (
        StatusCode::OK,
        Json(json!({
            "playabilityStatus": {"status":"OK"},
            "videoDetails": {
                "videoId":"aqz-KE-bpKQ",
                "title":"Fixture audio",
                "author":"Fixture artist",
                "lengthSeconds":"12",
                "thumbnail":{"thumbnails":[{"url":"https://img.youtube.com/fixture.jpg"}]}
            },
            "streamingData":{
                "serverAbrStreamingUrl":"https://r1---sn.googlevideo.com/videoplayback?fixture=1",
                "ustreamerConfig":"CAES",
                "adaptiveFormats":[{
                    "itag":itag,
                    "mimeType":"audio/webm; codecs=opus",
                    "approxDurationMs":"12000",
                    "averageBitrate":128000,
                    "audioSampleRate":"48000",
                    "audioChannels":2,
                    "lastModified":"1700000000000000",
                    "xtags":""
                }]
            }
        })),
    )
}

async fn iframe_api() -> &'static str {
    "var playerScript = '/s/player/abcdefgh/player_ias.vflset/en_US/base.js';"
}

async fn player_js() -> &'static str {
    "(function(){function Transform(url){this.url=url;} Transform.prototype.set=function(){}; Transform.prototype.get=function(){return this.url.replace(/n=[^&]+/, 'n=changed');}; _yt_player.Transform=Transform;})(); var config={signatureTimestamp:98765};"
}

async fn visitor() -> &'static str {
    "CgtsampleVisitorToken"
}

async fn search() -> Json<Value> {
    Json(json!({
        "contents": {
            "sectionListRenderer": {"contents": [{
                "itemSectionRenderer": {"contents": [
                    {"videoRenderer": {
                        "videoId":"aqz-KE-bpKQ",
                        "title":{"runs":[{"text":"Fixture one"}]},
                        "ownerText":{"runs":[{"text":"Artist one"}]},
                        "lengthText":{"simpleText":"2:34"},
                        "thumbnail":{"thumbnails":[{"url":"https://img.youtube.com/one.jpg"}]}
                    }},
                    {"videoRenderer": {
                        "videoId":"M7lc1UVf-VE",
                        "title":{"simpleText":"Fixture two"},
                        "lengthText":{"simpleText":"1:05"}
                    }}
                ]}
            }]}
        }
    }))
}

async fn mock_client(
    config: ClientConfig,
) -> (InnertubeClient, MockState, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let state = MockState {
        authenticated_calls: Arc::new(AtomicUsize::new(0)),
        guest_calls: Arc::new(AtomicUsize::new(0)),
        allow_hq: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        last_player_request: Arc::new(Mutex::new(None)),
    };
    let app = Router::new()
        .route("/youtubei/v1/player", post(player))
        .route("/youtubei/v1/search", post(|| async { search().await }))
        .route("/sw.js_data", get(visitor))
        .route("/iframe_api", get(iframe_api))
        .route(
            "/s/player/abcdefgh/player_ias.vflset/en_US/base.js",
            get(player_js),
        )
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let http = reqwest::Client::builder().build().unwrap();
    let store = AuthStore::new(
        std::env::temp_dir().join(format!("ytdlm-auth-policy-{}.json", uuid::Uuid::new_v4())),
    );
    let client = InnertubeClient::new(http, config, store)
        .with_base_url(Url::parse(&format!("{base}/")).unwrap());
    (client, state, server)
}

#[tokio::test]
async fn player_request_uses_discovered_signature_timestamp_and_legacy_preferences() {
    let (client, state, server) = mock_client(ClientConfig::default()).await;
    let result = client
        .resolve_context("aqz-KE-bpKQ", &StreamOptions::default())
        .await;
    let request = state.last_player_request.lock().unwrap().clone().unwrap();

    assert_eq!(
        request["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"],
        98_765
    );
    assert_eq!(
        request["playbackContext"]["contentPlaybackContext"]["audioQualityPreference"],
        "AUDIO_QUALITY_HIGH"
    );
    assert_eq!(
        request["playbackContext"]["contentPlaybackContext"]["html5Preference"],
        "HTML5_PREF_WANTS"
    );
    assert_eq!(request["context"]["client"]["hl"], "vi");
    assert_eq!(request["context"]["client"]["gl"], "VN");
    assert!(
        result.is_ok(),
        "player JS fallback should resolve: {result:?}"
    );
    server.abort();
}

#[tokio::test]
async fn bestaudio_falls_back_to_guest_after_hq_error() {
    let config =
        ClientConfig::default().with_tv_access_token(SecretString::new("fixture-token".into()));
    let (client, state, server) = mock_client(config).await;
    let options = StreamOptions {
        format: AudioFormat::BestAudio,
        guest: false,
        ..StreamOptions::default()
    };
    let context = client
        .resolve_context("aqz-KE-bpKQ", &options)
        .await
        .unwrap();
    assert!(context.track.is_guest);
    assert_eq!(context.format.itag, 251);
    assert_eq!(state.authenticated_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.guest_calls.load(Ordering::Relaxed), 1);
    assert!(!format!("{context:?}").contains("fixture=1"));
    server.abort();
}

#[tokio::test]
async fn default_format_uses_saved_premium_authorization() {
    let config =
        ClientConfig::default().with_tv_access_token(SecretString::new("fixture-token".into()));
    let (client, state, server) = mock_client(config).await;
    state.allow_hq.store(true, Ordering::Relaxed);

    let context = client
        .resolve_context("aqz-KE-bpKQ", &StreamOptions::default())
        .await
        .unwrap();

    assert_eq!(context.format.itag, 774);
    assert!(!context.track.is_guest);
    assert_eq!(state.authenticated_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.guest_calls.load(Ordering::Relaxed), 0);
    server.abort();
}

#[tokio::test]
async fn configured_guest_itag_is_applied_to_default_stream_options() {
    let config = ClientConfig {
        default_itag: 251,
        tv_access_token: Some(SecretString::new("fixture-token".into())),
        ..ClientConfig::default()
    };
    let (client, state, server) = mock_client(config).await;

    let context = client
        .resolve_context("aqz-KE-bpKQ", &StreamOptions::default())
        .await
        .unwrap();

    assert_eq!(context.format.itag, 251);
    assert!(context.track.is_guest);
    assert_eq!(state.authenticated_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.guest_calls.load(Ordering::Relaxed), 1);
    server.abort();
}

#[tokio::test]
async fn configured_force_guest_bypasses_saved_authorization() {
    let config = ClientConfig {
        force_guest: true,
        tv_access_token: Some(SecretString::new("fixture-token".into())),
        ..ClientConfig::default()
    };
    let (client, state, server) = mock_client(config).await;

    let context = client
        .resolve_context("aqz-KE-bpKQ", &StreamOptions::default())
        .await
        .unwrap();

    assert!(context.track.is_guest);
    assert_eq!(state.authenticated_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.guest_calls.load(Ordering::Relaxed), 1);
    server.abort();
}

#[tokio::test]
async fn guest_visitor_data_is_available_through_the_rust_api() {
    let (client, _, server) = mock_client(ClientConfig::default()).await;
    let visitor = client.get_guest_visitor_data(false).await;
    assert_eq!(visitor.as_deref(), Some("CgtsampleVisitorToken"));
    server.abort();
}

#[tokio::test]
async fn strict_774_reports_missing_token() {
    let (client, state, server) = mock_client(ClientConfig::default()).await;
    let options = StreamOptions {
        format: AudioFormat::Itag774,
        guest: false,
        strict_hq: true,
        ..StreamOptions::default()
    };
    let error = client
        .resolve_context("aqz-KE-bpKQ", &options)
        .await
        .unwrap_err();
    assert!(matches!(error, YtdlmError::Authentication(_)));
    assert_eq!(state.authenticated_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.guest_calls.load(Ordering::Relaxed), 0);
    server.abort();
}

#[tokio::test]
async fn authenticated_774_uses_the_token_only_for_the_hq_request() {
    let config =
        ClientConfig::default().with_tv_access_token(SecretString::new("fixture-token".into()));
    let (client, state, server) = mock_client(config).await;
    state.allow_hq.store(true, Ordering::Relaxed);
    let options = StreamOptions {
        format: AudioFormat::Itag774,
        guest: false,
        strict_hq: true,
        ..StreamOptions::default()
    };
    let context = client
        .resolve_context("aqz-KE-bpKQ", &options)
        .await
        .unwrap();
    assert!(!context.track.is_guest);
    assert_eq!(context.format.itag, 774);
    assert_eq!(state.authenticated_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.guest_calls.load(Ordering::Relaxed), 0);
    server.abort();
}

#[tokio::test]
async fn guest_context_never_contains_auth_headers() {
    let config =
        ClientConfig::default().with_tv_access_token(SecretString::new("must-not-leak".into()));
    let (client, state, server) = mock_client(config).await;
    let options = StreamOptions {
        format: AudioFormat::Itag251,
        guest: true,
        ..StreamOptions::default()
    };
    let context = client
        .resolve_context("aqz-KE-bpKQ", &options)
        .await
        .unwrap();
    assert!(context.track.is_guest);
    assert_eq!(state.authenticated_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.guest_calls.load(Ordering::Relaxed), 1);
    server.abort();
}

#[tokio::test]
async fn guest_search_respects_prefix_limit_and_parses_result_metadata() {
    let (client, _, server) = mock_client(ClientConfig::default()).await;
    let results = client.search_videos("ytsearch1:fixture", 5).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].video_id, "aqz-KE-bpKQ");
    assert_eq!(results[0].duration_sec, 154);
    assert_eq!(results[0].author, "Artist one");
    server.abort();
}

#[tokio::test]
async fn auth_store_round_trips_and_redacts_tokens() {
    use secrecy::ExposeSecret;

    let path = std::env::temp_dir().join(format!("ytdlm-auth-store-{}.json", uuid::Uuid::new_v4()));
    let store = AuthStore::new(&path);
    let tokens = ytdlm_rs::AuthTokens::new(
        SecretString::new("access-secret".into()),
        Some(SecretString::new("refresh-secret".into())),
        Some(42),
    );
    assert!(!format!("{tokens:?}").contains("access-secret"));
    assert!(!format!("{tokens:?}").contains("refresh-secret"));
    store.save(&tokens).await.unwrap();
    let loaded = store.load().await.unwrap().unwrap();
    assert_eq!(loaded.access_token().expose_secret(), "access-secret");
    assert_eq!(
        loaded.refresh_token().unwrap().expose_secret(),
        "refresh-secret"
    );
    store.clear().await.unwrap();
    assert!(store.load().await.unwrap().is_none());
}
