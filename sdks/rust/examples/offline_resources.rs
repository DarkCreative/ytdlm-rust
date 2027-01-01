//! Isolated CPU/working-set benchmark worker (PowerShell controller).
#![allow(dead_code)]
#[path = "offline_perf.rs"]
mod offline;

use bytes::{Buf, Bytes};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    hint::black_box,
    io::{self, BufRead},
    time::Instant,
};

fn main() {
    let args: Vec<_> = env::args().collect();
    let iterations: u32 = args[3].parse().unwrap();
    let mut input = Bytes::from(fs::read(&args[1]).unwrap());
    let mut packets = Vec::new();
    while !input.is_empty() {
        let n = input.get_u32() as usize;
        packets.push(input.split_to(n));
    }
    let case = args[2].as_str();
    let hash = match case {
        "stream" => {
            let mut hash = Sha256::new();
            offline::stream(&packets, Some(&mut hash));
            hash.finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        }
        "seekable" => Sha256::digest(offline::seekable(&packets))
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        _ => panic!("unknown resource workload"),
    };
    let run = || match case {
        "stream" => {
            black_box(offline::stream(&packets, None));
        }
        "seekable" => {
            black_box(offline::seekable(&packets));
        }
        _ => unreachable!(),
    };
    for _ in 0..16 {
        run();
    }
    let mut lines = io::stdin().lock().lines();
    println!(
        "READY {}",
        json!({"hash":hash,"iterations":iterations,"case":case})
    );
    assert_eq!(lines.next().unwrap().unwrap(), "go");
    let started = Instant::now();
    for _ in 0..iterations {
        run();
    }
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!("DONE {}", json!({"wall_ms":wall_ms}));
    assert_eq!(lines.next().unwrap().unwrap(), "exit");
}
