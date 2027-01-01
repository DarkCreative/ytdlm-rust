//! Rust half of the offline comparison. Run via bench/offline.cjs.
use std::{env, fs, hint::black_box, time::Instant};

use bytes::{Buf, Bytes};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use ytdlm_rs::{
    protocol::{UmpSegment, demux_ump},
    webm::{
        ClusterFileRange, CuePoint, WebmClusterAssembler, WebmEvent, build_seekable_webm_file,
        build_webm_cues, copy_and_patch_seekable_webm,
    },
};

fn samples<T>(iterations: u32, count: u32, mut run: impl FnMut() -> T) -> Vec<f64> {
    let mut times = Vec::new();
    for sample in 0..count + 3 {
        let start = Instant::now();
        for _ in 0..iterations {
            black_box(run());
        }
        if sample >= 3 {
            times.push(start.elapsed().as_secs_f64() * 1_000.0 / f64::from(iterations));
        }
    }
    times
}

pub(crate) fn stream(packets: &[Bytes], hash: Option<&mut Sha256>) -> (usize, u64, u64) {
    let segments = packets
        .iter()
        .flat_map(|p| demux_ump(p.clone(), 251).unwrap().segments);
    assemble(segments, hash)
}

// Retained, in-memory SDK helpers, not the network or the disk download API.
pub(crate) fn seekable(packets: &[Bytes]) -> Bytes {
    let mut asm = WebmClusterAssembler::default();
    for packet in packets {
        for segment in demux_ump(packet.clone(), 251).unwrap().segments {
            asm.feed(&segment).unwrap();
        }
    }
    asm.flush().unwrap();
    let result = build_seekable_webm_file(
        asm.raw_init_segment().unwrap(),
        asm.clusters(),
        asm.cluster_durations(),
        0,
        1.0,
    )
    .unwrap();
    result.bytes
}

fn assemble(
    segments: impl IntoIterator<Item = UmpSegment>,
    mut hash: Option<&mut Sha256>,
) -> (usize, u64, u64) {
    let mut asm = WebmClusterAssembler::with_options(1.0, false, 0);
    let mut visit = |events: Vec<WebmEvent>| {
        for event in events {
            if let WebmEvent::Cluster {
                timecode_ms,
                duration_ms,
                bytes,
            } = event
            {
                if let Some(digest) = hash.as_deref_mut() {
                    digest.update(timecode_ms.to_be_bytes());
                    digest.update(duration_ms.to_be_bytes());
                    digest.update((bytes.len() as u64).to_be_bytes());
                    digest.update(&bytes);
                }
                black_box(bytes);
            }
        }
    };
    for segment in segments {
        visit(asm.feed(&segment).unwrap());
    }
    visit(asm.flush().unwrap());
    (
        asm.clusters_count(),
        asm.total_bytes(),
        asm.total_cluster_duration_ms(),
    )
}

fn fragments(segments: &[UmpSegment], unknown: bool) -> Vec<UmpSegment> {
    let mut result = vec![segments[0].clone()];
    for segment in &segments[1..] {
        let mut bytes = segment.payload.to_vec();
        if unknown {
            assert_eq!(bytes[4] & 0xe0, 0x20);
            bytes[4..7].copy_from_slice(&[0x3f, 0xff, 0xff]);
        }
        for chunk in bytes.chunks(4096) {
            result.push(UmpSegment {
                payload: Bytes::copy_from_slice(chunk),
                ..segment.clone()
            });
        }
    }
    result
}

// Time only the writer, never fixture generation or validation. Use real anonymous files.
fn file_case(segments: &[UmpSegment], count: u32) -> Value {
    use std::io::{Read, Write};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut spool = tempfile::tempfile().unwrap();
    let init_len = segments[0].payload.len() as u64;
    spool.write_all(&segments[0].payload).unwrap();
    let mut ranges = Vec::new();
    let mut offset = init_len;
    for segment in &segments[1..] {
        let length = segment.payload.len() as u64;
        ranges.push(ClusterFileRange {
            offset,
            length,
            timecode_ms: segment.start_ms,
            duration_ms: segment.duration_ms,
        });
        spool.write_all(&segment.payload).unwrap();
        offset += length;
    }
    let mut source = tokio::fs::File::from_std(spool);
    let mut elapsed = Vec::new();
    let mut checksum = String::new();
    for round in 0..count + 3 {
        let mut output = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let start = Instant::now();
        let info = runtime
            .block_on(copy_and_patch_seekable_webm(
                &mut source,
                0..init_len,
                &ranges,
                &mut output,
                0,
                1.0,
            ))
            .unwrap();
        if round >= 3 {
            elapsed.push(start.elapsed().as_secs_f64() * 1_000.0);
        }
        if round == 0 || round == count + 2 {
            use std::io::Seek;
            let mut output = runtime.block_on(output.into_std());
            output.rewind().unwrap();
            let mut bytes = Vec::new();
            output.read_to_end(&mut bytes).unwrap();
            assert_eq!(info.bytes_written, bytes.len() as u64);
            let digest = Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            if round == 0 {
                checksum = digest;
            } else {
                assert_eq!(checksum, digest);
            }
        }
    }
    json!({"times": elapsed, "hash": checksum})
}

fn main() {
    let args = env::args().collect::<Vec<_>>();
    let mut input = Bytes::from(fs::read(&args[1]).unwrap());
    let count = args[2].parse::<u32>().unwrap();
    let mut packets = Vec::new();
    while !input.is_empty() {
        let size = input.get_u32() as usize;
        packets.push(input.split_to(size));
    }
    let segments: Vec<_> = packets
        .iter()
        .flat_map(|p| demux_ump(p.clone(), 251).unwrap().segments)
        .collect();
    let mut hash = Sha256::new();
    let totals = stream(&packets, Some(&mut hash));
    let stream_times = samples(8, count, || stream(&packets, None));
    let mut results = json!({"stream":{"times":stream_times, "hash":hash.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>(), "totals": totals}});
    for (name, unknown) in [("fragmented", false), ("unknown", true)] {
        let parts = fragments(&segments, unknown);
        let mut hash = Sha256::new();
        assert_eq!(assemble(parts.iter().cloned(), Some(&mut hash)), totals);
        let times = samples(if unknown { 1 } else { 8 }, count, || {
            assemble(parts.iter().cloned(), None)
        });
        results[name] = json!({"times":times, "hash": hash.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>(), "totals":totals});
    }
    let cues: Vec<_> = (0..2048)
        .map(|i| CuePoint {
            timecode: i * 5000,
            cluster_offset: 4096 + i * 76813,
        })
        .collect();
    let hash = Sha256::digest(build_webm_cues(&cues, 1).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let times = samples(16, count, || build_webm_cues(&cues, 1).unwrap());
    results["cues"] = json!({"times":times, "hash":hash});
    let hash = Sha256::digest(seekable(&packets))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let times = samples(3, count, || seekable(&packets));
    results["seekable"] = json!({"times":times, "hash":hash});
    results["file"] = file_case(&segments, count);
    assert_eq!(results["file"]["hash"], results["seekable"]["hash"]);
    println!("{results}");
}
