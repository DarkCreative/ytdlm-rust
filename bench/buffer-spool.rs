//! Controlled in-memory vs disk staging comparison, isolated cfg(test) only.
use super::*;
use crate::{protocol::demux_ump, webm::WebmClusterAssembler};
use bytes::Buf;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::Instant;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Run only from the isolated benchmark binary"]
async fn adaptive_buffer_staging() {
    let fixture = std::env::var_os("YTDLM_BENCH_FILE").unwrap();
    let mut input = Bytes::from(std::fs::read(fixture).unwrap());
    let fixture_bytes = input.len();
    let mut assembler = WebmClusterAssembler::with_options(1.0, false, 0);
    let mut events = Vec::new();
    while !input.is_empty() {
        let len = input.get_u32() as usize;
        for s in demux_ump(input.split_to(len), 251).unwrap().segments {
            events.extend(assembler.feed(&s).unwrap());
        }
    }
    events.extend(assembler.flush().unwrap());
    let duration_ms = assembler.max_end_time_ms();
    let mut rows = Vec::new();
    let mut expected = None;
    for pair in 0..24 {
        for file in [pair % 2 == 1, pair % 2 == 0] {
            let start = Instant::now();
            let mut spool = if file {
                WebmSpool::new().unwrap()
            } else {
                WebmSpool::for_buffer(MEMORY_SPOOL_LIMIT)
            };
            for event in &events {
                spool.push(event.clone()).await.unwrap();
            }
            let used_disk = matches!(&spool.storage, SpoolStorage::File(_));
            assert_eq!(
                used_disk,
                file || spool.position > MEMORY_SPOOL_LIMIT as u64
            );
            let (bytes, stats) = spool.finalize_buffer(duration_ms, 1.0).await.unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            let hash = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
            assert_eq!(bytes.len() as u64, stats.bytes_written);
            if let Some(expected) = &expected {
                assert_eq!(expected, &hash);
            } else {
                expected = Some(hash.clone());
            }
            if pair >= 3 {
                rows.push(json!({"pair":pair-3,"file_forced":file,"used_disk":used_disk,"ms":ms,"hash":hash,"size":bytes.len()}));
            }
        }
    }
    println!(
        "LOOPBACK_RESULT {}",
        json!({"fixture_bytes":fixture_bytes,"threshold_bytes":MEMORY_SPOOL_LIMIT,"rows":rows})
    );
}
