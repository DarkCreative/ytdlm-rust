use secrecy::SecretString;
use ytdlm_rs::{ServerConfig, YtdlmClient, start_server};

fn config(api_key: Option<SecretString>) -> ServerConfig {
    ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        api_key,
    }
}

#[tokio::test]
async fn binds_a_dns_hostname() {
    let mut config = config(None);
    config.host = "localhost".to_owned();
    let server = start_server(YtdlmClient::default(), config).await.unwrap();
    assert!(server.local_addr().ip().is_loopback());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn health_route_returns_ok() {
    let server = start_server(YtdlmClient::default(), config(None))
        .await
        .unwrap();
    let response = reqwest::get(format!("http://{}/health", server.local_addr()))
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["status"],
        "ok"
    );
    let response = reqwest::get(format!("http://{}/", server.local_addr()))
        .await
        .unwrap();
    let health = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["service"], "ytdlm");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert!(health["endpoints"].as_array().unwrap().len() >= 3);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn cors_preflight_is_handled_before_api_key_authentication() {
    let server = start_server(
        YtdlmClient::default(),
        config(Some(SecretString::from("expected-secret"))),
    )
    .await
    .unwrap();
    let response = reqwest::Client::new()
        .request(
            reqwest::Method::OPTIONS,
            format!("http://{}/stream", server.local_addr()),
        )
        .header("origin", "https://example.test")
        .header("access-control-request-method", "GET")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn head_stream_route_resolves_request_validation_without_streaming_body() {
    let server = start_server(YtdlmClient::default(), config(None))
        .await
        .unwrap();
    let response = reqwest::Client::new()
        .head(format!("http://{}/stream", server.local_addr()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn api_key_rejects_missing_and_wrong_values_consistently() {
    let server = start_server(
        YtdlmClient::default(),
        config(Some(SecretString::from("expected-secret"))),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let missing = client
        .get(format!("http://{}/health", server.local_addr()))
        .send()
        .await
        .unwrap();
    let wrong = client
        .get(format!("http://{}/health", server.local_addr()))
        .header("x-api-key", "wrong-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(missing.text().await.unwrap(), wrong.text().await.unwrap());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn api_key_accepts_header_and_bearer_forms() {
    let server = start_server(
        YtdlmClient::default(),
        config(Some(SecretString::from("expected-secret"))),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let header = client
        .get(format!("http://{}/health", server.local_addr()))
        .header("x-api-key", "expected-secret")
        .send()
        .await
        .unwrap();
    let bearer = client
        .get(format!("http://{}/health", server.local_addr()))
        .bearer_auth("expected-secret")
        .send()
        .await
        .unwrap();
    assert!(header.status().is_success());
    assert!(bearer.status().is_success());
    server.shutdown().await.unwrap();
}
