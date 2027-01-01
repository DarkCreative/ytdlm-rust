//! Isolated, paired loopback initialization benchmark. Not linked into release binaries.
use super::*;
use crate::webm::{ClusterFileRange, copy_and_patch_seekable_webm};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, Cursor},
    time::Instant,
};

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Run only from bench/init-latency.cjs"]
async fn paired_first_useful_init() {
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
    println!("LOOPBACK_RESULT {}", serde_json::json!({"ready":true}));
    for op in std::io::stdin().lock().lines() {
        let op = op.unwrap();
        if op == "exit" {
            break;
        }
        let (warm, full) = match op.as_str() {
            "cold" => (false, false),
            "warm" => (true, false),
            "full" => (true, true),
            _ => panic!("unknown benchmark command"),
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        if warm {
            let ready = client
                .get(url.join("/fixture-ready").unwrap())
                .send()
                .await
                .unwrap();
            assert_eq!(ready.status(), 200);
            assert_eq!(ready.bytes().await.unwrap().as_ref(), b"ready");
        }
        let start = Instant::now();
        let context = super::loopback_bench::synthetic_context(url.clone());
        let duration_ms = context.track.duration_ms;
        let mut session =
            SabrSession::from_deciphered(context, client, url.clone(), StreamOptions::default())
                .unwrap();
        let mut init = None;
        let mut first_ms = None;
        let mut first_cluster_ms = None;
        let mut pos = 0;
        let mut parts = Vec::new();
        let mut ranges = Vec::new();
        let ms = |d: Duration| d.as_secs_f64() * 1_000.0;
        loop {
            let events = session.next_events().await.unwrap();
            let ready_ms = ms(start.elapsed());
            for event in events {
                let bytes = match event {
                    WebmEvent::Init(bytes) => {
                        assert!(first_ms.replace(ready_ms).is_none());
                        init = Some(bytes.clone());
                        bytes
                    }
                    WebmEvent::Cluster {
                        timecode_ms,
                        duration_ms,
                        bytes,
                    } => {
                        first_cluster_ms.get_or_insert(ready_ms);
                        ranges.push(ClusterFileRange {
                            timecode_ms,
                            duration_ms,
                            offset: pos,
                            length: bytes.len() as u64,
                        });
                        bytes
                    }
                };
                pos += bytes.len() as u64;
                parts.push(bytes);
            }
            if !full || session.is_finished() {
                break;
            }
        }
        let complete_ms = ms(start.elapsed());
        let init = init.unwrap();
        let mut first_file = None;
        let mut first_cluster_hash = None;
        if full {
            let spool_bytes: Bytes = parts.into_iter().flatten().collect::<Vec<u8>>().into();
            let mut spool = Cursor::new(spool_bytes);
            let mut output = Cursor::new(Vec::new());
            let stats = copy_and_patch_seekable_webm(
                &mut spool,
                0..init.len() as u64,
                &ranges,
                &mut output,
                duration_ms,
                1.0,
            )
            .await
            .unwrap();
            assert_eq!(stats.bytes_written, output.get_ref().len() as u64);
            first_file = Some(hash(output.get_ref()));
        } else {
            assert_eq!(ranges.len(), 1);
            first_cluster_hash = Some(hash(&parts[1]));
        }
        println!(
            "LOOPBACK_RESULT {}",
            serde_json::json!({
                "first_ms": first_ms.unwrap(),
                "first_cluster_ms": first_cluster_ms.unwrap(),
                "complete_ms": if full { Some(complete_ms) } else { None },
                "init_bytes": init.len(),
                "init_digest": hash(&init),
                "first_cluster_digest": first_cluster_hash,
                "file_digest": first_file,
            })
        );
    }
}
