# Offline WebM benchmarks

These commands do not call a provider, read account state, or require a media file.
They compare the **checkout's** JavaScript modules (`src/protobuf.js` and
`src/webm.js`) against the compiled Rust SDK. The tests measure local work, **not**
DNS, TLS, server latency, bandwidth, rate limiting, audio decoding or FFmpeg.

## Run from the repository root

With a working native Rust linker and Node.js, build the optimized workspace and
benchmark with identical features. Add `--offline` to Cargo commands if the locked
dependencies are already cached. The paths below use PowerShell on Windows:

```powershell
cargo test --locked --release --workspace --all-features
cargo build --locked --release --workspace --all-features
cargo build --locked --release --workspace --all-features --example offline_perf
node bench/offline.cjs .\target\release\examples\offline_perf.exe > .\target\offline.json
node bench/offline-startup.cjs .\target\release\ytdlm.exe > .\target\startup.json
```

On Unix use the corresponding paths without `.exe`. If using a custom Cargo target
directory, point both commands at the binaries in that directory. To include an
older Rust release, build **the same benchmark harness** against that source in a
separate target directory. Pass the older executable as the second argument after
the new one to each Node script. No Git checkout/reset is needed. Do not run builds
or other CPU-intensive work while timing. Raw samples are JSON on stdout; summaries
are printed on stderr.

## What is timed

The generated fixture has a minimal Opus track initializer and 72 fixed-size WebM
clusters, each containing 250 synthetic 20 ms SimpleBlocks with 300 bytes of opaque
payload. That represents 360 seconds, not a decodable audio recording. Each packet
contains one UMP header and one data part. Input creation, file loading, hashing
and verification are outside the timed CPU loops.

- `stream`: UMP demux, non-retaining assembly and flush. The SHA-256 input includes
  each emitted cluster's timestamp, duration, length and bytes in order. The engines
  handle streaming initialization differently, so it is not part of this digest.
- `fragmented`: pre-demuxed data fed to the assembler in 4 KiB pieces. The checksum
  must match the complete-packet path.
- `seekable`: demux, retaining assembly and the in-memory seekable-file builders.
  Here the SHA-256 covers the **entire** output, including the init, seek head and
  cues. This exercises SDK helpers, not the network download-to-buffer API.
- `cues`: encode identical 2,048 timestamp/offset pairs and compare the EBML bytes.
- `unknown` (Rust only): open-ended clusters in 4 KiB pieces. JavaScript rewrites
  their size fields, so this is not a cross-engine byte comparison.
- `file` (Rust only): seekable writer from a prepopulated temporary spool to an
  empty temporary file, through flush. Excludes source generation, file creation,
  durable sync and final rename. Its bytes must match `seekable`.
- `offline-startup.cjs`: fresh `--version` process per sample, with a warm OS cache
  and rotated launch order. Versions are checked, not required to match between
  JS and Rust, since the two packages intentionally have different versions.

Three warm-up batches precede 21 measured batches per case, using nearest-rank
p50 and p95 of milliseconds per operation. Batches contain 8 runs for stream and
fragmented, 3 for seekable, 16 for cues and 1 for other cases. The engine runs are
sequential (JS, optional Rust baseline, Rust current), not concurrent. Repeat on
the target hardware; allocator, filesystem cache and clock scaling can affect tails.

## Implementation references

- [Bytes shared ownership](https://docs.rs/bytes/latest/bytes/struct.Bytes.html)
- [Tokio file I/O batching](https://docs.rs/tokio/latest/tokio/fs/index.html)
  and [explicit BufWriter flush](https://docs.rs/tokio/latest/tokio/io/struct.BufWriter.html)
- [Matroska Segment and Cluster schema, RFC 9559](https://www.rfc-editor.org/rfc/rfc9559.html#section-5.1.3)
- [Rust black_box](https://doc.rust-lang.org/stable/std/hint/fn.black_box.html)

## Reference run: Windows x64, 2026-12-16

Ryzen 5 5600, Node.js 24.18.0 (checkout JS 1.1.1), rustc 1.100.1,
x86_64-pc-windows-gnu release with the local Zig 0.17.1 linker, all workspace
features enabled. The baseline was the local Rust 2.0.0 source **before these
edits**, not Git HEAD or an older published version. Each cell is **p50 / p95
in milliseconds**. Ratios compare medians; lower time is better.

| Case | JavaScript | Rust before | Rust now | JS / now | Before / now |
|---|---:|---:|---:|---:|---:|
| stream | 3.8993 / 5.0263 | 0.4255 / 0.4689 | 0.1242 / 0.1512 | 31.39× | 3.43× |
| fragmented | 1.4565 / 1.8243 | 0.5728 / 0.6879 | 0.3066 / 0.3585 | 4.75× | 1.87× |
| seekable | 7.1670 / 8.9679 | 4.3840 / 4.8668 | 3.3327 / 4.1014 | 2.15× | 1.32× |
| cues | 2.6581 / 2.8958 | 1.9308 / 2.1128 | 0.0387 / 0.0399 | 68.64× | 49.86× |
| file | n/a | 5.6632 / 6.2581 | 2.5731 / 2.9613 | n/a | 2.20× |
| unknown | n/a | 30.0537 / 34.1615 | 0.4641 / 0.5763 | n/a | 64.76× |
| startup | 59.1202 / 65.6774 | 22.2035 / 25.4526 | 22.3738 / 24.6013 | 2.64× | 0.99× |

SHA-256 of the input packet file: `cc7b775b2eba41afe6de83868c48c84b6f5e0298321337d09e2b9ce25ff8a8fe`.
The 5,528,267-byte seekable output (including all headers and payloads) matched
across the JS and Rust builders and the Rust spool writer: `966c4feea516fad58ac180d4479d2c6d2ab9d7b954d1d62571872c6cfcdef6fd`.
The startup row is a control, not a claim that the CLI became faster. Neither
the cue microbenchmark nor the unknown-size stress case represents a typical
download. No live-provider speedup is inferred.
