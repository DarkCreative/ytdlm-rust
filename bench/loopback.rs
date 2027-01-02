//! Benchmark-only tests. Included in an isolated SDK copy by prepare-loopback.ps1.
use super::*;
use crate::webm::{ClusterFileRange, copy_and_patch_seekable_webm};
use sha2::{Digest, Sha256};
use std::time::Instant;
use tokio::io::{AsyncWriteExt, BufWriter};

const SEGMENTS: u64 = 96;
const STEP: u64 = 5_000;

pub(super) fn synthetic_context(url: Url) -> SabrContext {
    use crate::{AuthMode, FormatMetadata, TrackInfo};
    SabrContext {
        video_id: "local-fixture".into(),
        track: TrackInfo {
            video_id: "local-fixture".into(),
            url: url.to_string(),
            title: "Synthetic tape".into(),
            author: "Local benchmark".into(),
            duration_sec: (SEGMENTS * STEP / 1000),
            duration_ms: SEGMENTS * STEP,
            effective_duration_ms: SEGMENTS * STEP,
            itag: 251,
            is_guest: true,
            mode: "local-fixture".into(),
            mime_type: "audio/webm; codecs=opus".into(),
            bitrate: 170_400,
            sample_rate: 48_000,
            channels: 2,
            speed: 1.0,
            preserve_pitch: true,
            atempo_filter: "atempo=1.0".into(),
            filename: "fixture.webm".into(),
            thumbnail: None,
        },
        format: FormatMetadata {
            itag: 251,
            mime_type: "audio/webm; codecs=opus".into(),
            bitrate: 170_400,
            content_length: 0,
            sample_rate: 48_000,
            channels: 2,
            last_modified: 0,
            xtags: None,
        },
        player_js_url: url.clone(),
        raw_sabr_url: url,
        ustreamer_config: Bytes::from_static(&[0; 24]),
        client_version: "local-fixture".into(),
        auth_mode: AuthMode::Guest, // Inert enum value; metadata, auth and player resolution are never invoked.
    }
}

fn report(value: serde_json::Value) {
    println!("LOOPBACK_RESULT {value}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Run only through bench/loopback.cjs"]
async fn loopback_transport_benchmark() {
    let url = Url::parse(&std::env::var("YTDLM_BENCH_LOCAL_URL").unwrap()).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.scheme() == "http");
    assert_eq!(url.path(), "/fixture-ump");
    assert!(url.username().is_empty() && url.password().is_none() && url.query().is_none());
    let depth: usize = std::env::var("YTDLM_SABR_PIPELINE_DEPTH")
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=MAX_PIPELINE_DEPTH).contains(&depth));
    assert_eq!(depth, pipeline_depth());
    crate::ensure_crypto_provider();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut samples = Vec::new();
    for round in 0..15 {
        let to_file = round >= 7;
        let mut spool = if to_file {
            Some(BufWriter::with_capacity(
                256 * 1024,
                tokio::fs::File::from_std(tempfile::tempfile().unwrap()),
            ))
        } else {
            None
        };
        let mut output = to_file.then(|| tokio::fs::File::from_std(tempfile::tempfile().unwrap()));
        let mut media = Vec::with_capacity(10_300_000);
        let mut bytes_written = 0_u64;
        let mut ranges = Vec::new();
        let mut init = None;
        let mut first = None;
        let mut cluster = None;
        let start = Instant::now();
        // The pre-existing cfg(test) seam accepts loopback. No real metadata/player/session auth.
        let mut session = SabrSession::from_deciphered(
            synthetic_context(url.clone()),
            client.clone(),
            url.clone(),
            StreamOptions::default(),
        )
        .unwrap();
        while !session.is_finished() {
            for event in session.next_events().await.unwrap() {
                first.get_or_insert(start.elapsed());
                let bytes = match event {
                    WebmEvent::Init(bytes) => {
                        assert!(init.replace(bytes.len() as u64).is_none());
                        bytes
                    }
                    WebmEvent::Cluster {
                        timecode_ms,
                        duration_ms,
                        bytes,
                    } => {
                        cluster.get_or_insert((start.elapsed(), bytes_written));
                        ranges.push(ClusterFileRange {
                            timecode_ms,
                            duration_ms,
                            offset: bytes_written,
                            length: bytes.len() as u64,
                        });
                        bytes
                    }
                };
                if let Some(spool) = &mut spool {
                    spool.write_all(&bytes).await.unwrap();
                } else {
                    media.extend_from_slice(&bytes);
                }
                bytes_written += bytes.len() as u64;
            }
        }
        let elapsed = start.elapsed();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        assert_eq!(ranges.len() as u64, SEGMENTS);
        let (cluster_tick, cluster_offset) = cluster.unwrap();
        if let (Some(mut spool), Some(mut output)) = (spool, output.take()) {
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            spool.flush().await.unwrap();
            let stat = copy_and_patch_seekable_webm(
                &mut spool.into_inner(),
                0..init.unwrap(),
                &ranges,
                &mut output,
                SEGMENTS * STEP,
                1.0,
            )
            .await
            .unwrap();
            output.sync_all().await.unwrap();
            let file_ms = ms(start.elapsed());
            output.rewind().await.unwrap();
            output.read_to_end(&mut media).await.unwrap();
            assert_eq!(stat.bytes_written, media.len() as u64);
            samples.push(serde_json::json!({"file_ms":file_ms,"size":media.len(),"sha256":Sha256::digest(&media).iter().map(|b| format!("{b:02x}")).collect::<String>()}));
        } else {
            let mut cluster_hash = Sha256::new();
            for range in &ranges {
                cluster_hash.update(range.timecode_ms.to_be_bytes());
                cluster_hash.update(range.duration_ms.to_be_bytes());
                cluster_hash.update(range.length.to_be_bytes());
                cluster_hash
                    .update(&media[range.offset as usize..(range.offset + range.length) as usize]);
            }
            let row = serde_json::json!({
                "first_ms":ms(first.unwrap()), "complete_ms":ms(elapsed),
                "post_cluster_MBps": (bytes_written - cluster_offset) as f64 / 1e6 / (elapsed - cluster_tick).as_secs_f64(),
                "clusters_sha256":cluster_hash.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>(),
                "cluster_bytes": bytes_written - init.unwrap()
            });
            if round > 0 {
                report(row);
            }
        }
    }
    report(serde_json::json!({"depth":depth,"downloads":samples}));
}

#[tokio::test]
#[ignore = "Run only through bench/loopback.cjs"]
async fn loopback_gateway_health() {
    let gateway = crate::start_server(
        crate::YtdlmClient::default(),
        crate::ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            api_key: None,
        },
    )
    .await
    .unwrap();
    report(serde_json::json!({"health_url":format!("http://{}/health", gateway.local_addr())}));
    tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        std::io::stdin().read_line(&mut s).unwrap();
    })
    .await
    .unwrap();
    gateway.shutdown().await.unwrap();
}
