#[tokio::test]
async fn identical_http_requests_reuse_a_single_audio_source() {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::Router;
    use bytes::Bytes;
    use secrecy::SecretString;
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, mpsc};
    use tokio_stream::wrappers::ReceiverStream;

    use crate::{Result, StreamOptions, YtdlmClient};

    use super::shared_stream::{SharedStreamKey, SharedStreamRegistry};
    use super::{
        AudioOpenFuture, BoxAudioStream, ServerConfig, ServerState, parse_options,
        server_router_with_state,
    };

    fn synthetic_test_track() -> crate::TrackInfo {
        crate::TrackInfo {
            video_id: "test-video".into(),
            url: "https://example.invalid/test-video".into(),
            title: "Synthetic track".into(),
            author: "test".into(),
            duration_sec: 1,
            duration_ms: 1_000,
            effective_duration_ms: 1_000,
            itag: 251,
            is_guest: true,
            mode: "sabr".into(),
            mime_type: "audio/webm".into(),
            bitrate: 128_000,
            sample_rate: 48_000,
            channels: 2,
            speed: 1.0,
            preserve_pitch: true,
            atempo_filter: String::new(),
            filename: "test.webm".into(),
            thumbnail: None,
        }
    }

    let open_count = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel::<Result<Bytes>>(4);
    let receiver = Arc::new(Mutex::new(Some(receiver)));
    let receiver_for_opener = Arc::clone(&receiver);
    let open_count_for_opener = Arc::clone(&open_count);
    let audio_opener = Arc::new(move |_target: String, _options: StreamOptions| {
        open_count_for_opener.fetch_add(1, Ordering::SeqCst);
        let receiver = Arc::clone(&receiver_for_opener);
        Box::pin(async move {
            let receiver = receiver
                .lock()
                .await
                .take()
                .expect("synthetic audio source should only open once");
            let source: BoxAudioStream = Box::pin(ReceiverStream::new(receiver));
            Ok((synthetic_test_track(), source))
        }) as AudioOpenFuture
    });
    let registry = SharedStreamRegistry::new();
    let client = YtdlmClient::default();
    let state = ServerState {
        client: client.clone(),
        shared_streams: registry.clone(),
        audio_opener,
    };
    let app: Router = server_router_with_state(
        state,
        ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            api_key: None::<SecretString>,
        },
    );
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://{address}/stream?v=test-video&itag=251&guest=1");
    let http = reqwest::Client::new();

    let first = http.get(&url).send().await.unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    assert_eq!(first.headers()["x-video-id"], "test-video");
    sender
        .send(Ok(Bytes::from_static(b"prefix-")))
        .await
        .unwrap();

    let mut options =
        parse_options(Some("251"), None, Some("1"), 0, false, None, None, None).unwrap();
    client.apply_client_defaults(&mut options);
    let key = SharedStreamKey::from_options("test-video", &options).unwrap();
    registry.wait_for_bytes(&key, 7).await;

    let second = http.get(&url).send().await.unwrap();
    assert_eq!(second.status(), reqwest::StatusCode::OK);
    sender
        .send(Ok(Bytes::from_static(b"suffix")))
        .await
        .unwrap();
    drop(sender);

    let (first_bytes, second_bytes) = tokio::join!(first.bytes(), second.bytes());
    assert_eq!(first_bytes.unwrap().as_ref(), b"prefix-suffix");
    assert_eq!(second_bytes.unwrap().as_ref(), b"prefix-suffix");
    assert_eq!(open_count.load(Ordering::SeqCst), 1);

    server.abort();
}
