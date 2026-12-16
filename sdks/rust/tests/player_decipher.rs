use std::sync::Arc;

use axum::{Router, routing::get};
use url::Url;
use ytdlm_rs::{ClientConfig, PlayerDecipher};

const URL_DECODER_SCRIPT: &str = r#"
if (typeof process !== "undefined" || typeof require !== "undefined") {
  throw new Error("host API leaked into player context");
}
globalThis._yt_player = {};
_yt_player.Decoder = function (input) { this.input = input; };
_yt_player.Decoder.prototype.set = function () {};
_yt_player.Decoder.prototype.get = function () {};
_yt_player.Decoder.prototype.decode = function () {
  const url = new URL(this.input);
  url.searchParams.set("n", "decoded-value");
  return url.toString();
};
"#;

async fn player_server(script: &'static str) -> (Url, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let source = Arc::new(script.to_owned());
    let app = Router::new().route(
        "/base.js",
        get(move || {
            let source = Arc::clone(&source);
            async move { source.as_str().to_owned() }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (
        Url::parse(&format!("http://{address}/base.js")).unwrap(),
        server,
    )
}

fn decipher(http: reqwest::Client, cache: &std::path::Path) -> PlayerDecipher {
    PlayerDecipher::new(http, ClientConfig::default()).with_cache_dir(cache)
}

#[tokio::test]
async fn executes_signature_transform_from_synthetic_player() {
    let (player_url, server) = player_server(URL_DECODER_SCRIPT).await;
    let cache = tempfile::tempdir().unwrap();
    let decipher = decipher(reqwest::Client::new(), cache.path());
    let stream_url =
        Url::parse("https://r1---sn.googlevideo.com/videoplayback?n=original&keep=1").unwrap();
    let result = decipher
        .decipher_sabr_url(&stream_url, &player_url)
        .await
        .unwrap();
    assert_eq!(
        result.query_pairs().find(|(key, _)| key == "n").unwrap().1,
        "decoded-value"
    );
    assert_eq!(
        result
            .query_pairs()
            .find(|(key, _)| key == "keep")
            .unwrap()
            .1,
        "1"
    );
    server.abort();
}

#[tokio::test]
async fn deciphers_n_query_parameter_without_host_process_globals() {
    let (player_url, server) = player_server(URL_DECODER_SCRIPT).await;
    let cache = tempfile::tempdir().unwrap();
    let decipher = decipher(reqwest::Client::new(), cache.path());
    let stream_url =
        Url::parse("https://r1---sn.googlevideo.com/videoplayback?n=challenge").unwrap();
    let result = decipher
        .decipher_sabr_url(&stream_url, &player_url)
        .await
        .unwrap();
    assert_ne!(
        result.query_pairs().find(|(key, _)| key == "n").unwrap().1,
        "challenge"
    );
    server.abort();
}

#[tokio::test]
async fn rejects_malformed_transform_program() {
    let (player_url, server) = player_server("function broken( {").await;
    let cache = tempfile::tempdir().unwrap();
    let decipher = decipher(reqwest::Client::new(), cache.path());
    let stream_url =
        Url::parse("https://r1---sn.googlevideo.com/videoplayback?n=challenge").unwrap();
    let error = decipher
        .decipher_sabr_url(&stream_url, &player_url)
        .await
        .unwrap_err();
    assert!(matches!(error, ytdlm_rs::YtdlmError::Decipher(_)));
    server.abort();
}

#[tokio::test]
async fn does_not_expose_host_process_global() {
    let (player_url, server) = player_server(URL_DECODER_SCRIPT).await;
    let cache = tempfile::tempdir().unwrap();
    let decipher = decipher(reqwest::Client::new(), cache.path());
    let stream_url = Url::parse("https://r1---sn.googlevideo.com/videoplayback?n=before").unwrap();
    let result = decipher
        .decipher_sabr_url(&stream_url, &player_url)
        .await
        .unwrap();
    assert_eq!(
        result.query_pairs().find(|(key, _)| key == "n").unwrap().1,
        "decoded-value"
    );
    server.abort();
}

#[tokio::test]
async fn automatic_decipher_helper_leaves_urls_without_challenges_untouched() {
    let cache = tempfile::tempdir().unwrap();
    let decipher = decipher(reqwest::Client::new(), cache.path());
    let stream_url = Url::parse("https://r1---sn.googlevideo.com/videoplayback?keep=1").unwrap();

    assert_eq!(
        decipher.decipher_sabr_url_auto(&stream_url).await.unwrap(),
        stream_url
    );
}
