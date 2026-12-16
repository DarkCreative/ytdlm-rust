# Local transport benchmark

For the balanced first-init follow-up, see [paired first useful WebM benchmark](INIT_LATENCY.md). The initial latency table below is historical.

This is a repeatable localhost benchmark of the current ytdlm checkout. It does
not use YouTube, any media IDs or keys, accounts, DNS, TLS, tokens, player
resolution, visitor lookups, third-party services or proxy routes.

## Included

- **Actual CLI startup:** Node runs the checked-in JavaScript CLI and the
  optimized Rust executable with `--version` in fresh processes. Three warm-up
  pairs, 21 measured pairs, warm OS cache. Startup includes process launch,
  unlike the older PowerShell harness. Results: median and nearest-rank p95.
- **Actual Gateway health handlers:** six consecutive requests on one fresh
  loopback instance per engine. Request 1 uses a fresh HTTP connection; requests
  2–6 use keep-alive. They are connection-warm, not hits in a metadata cache.
  Use of the SDK server avoids the production Rust CLI's provider prewarm.
- **Synthetic streaming:** (1) the actual Rust transport/lookahead, demux and
  WebM assembler through the existing loopback-only test seam, (2) the real
  JavaScript demux and WebM assembler with a serial benchmark HTTP adapter.
  One warm-up, six measured streams per engine/group. Time is transport start
  to first initialization event and to end of stream, not CLI stdout time.
  MB/s uses decimal MB and measures from the first Cluster event through EOF.
- **Synthetic durable file export:** eight complete files per engine/group.
  Includes the same transport, assembly, the real seekable WebM writer, and
  final file sync. It does not include provider resolution, CLI startup,
  output-file creation or final rename. JavaScript builds in memory; Rust
  spools to a temporary file. The different I/O paths are intentional.
  The reported comparison is the median of eight and the slowest trial.
- For **every** file verify its expected size and full SHA-256 after timing.
  Every stream must match the fixture's ordered SHA-256 of all Cluster bytes,
  timestamps, lengths and durations. The equivalent JS and Rust Cluster payloads
  match independently of how the initial streaming metadata is patched.
- Each response waits 12 ms, then writes 64 KiB slices with 2 ms between slices.
  These are programmatic delays, not a measured ISP or CDN bandwidth limit.
  Engines run sequentially and group order is rotated. Rust depth is confirmed
  both in the worker and by peak concurrent requests measured at the fixture
  server. JavaScript stays serial in every group.
- Current Rust accepts depths 1–6 and defaults to 6. **Depth 8 is unsupported**
  and is not run; configuring it would fall back to 6. Synthetic fixture results
  do not establish the best live default.

## Not included

Positive `info`, `search`, and provider-backed Gateway `/stream` calls require
production-provider behavior; they are intentionally not called. Replacing
them with constant mock handlers would not measure those production paths.
The transport rows below are **not directly comparable** to the older live
CLI/Gateway timings. This benchmark does not cover codecs or FFmpeg.

## Run

From the repository root on Windows, with Node.js and cached locked Rust
dependencies installed, plus a native linker for your chosen toolchain:

```powershell
pwsh -NoProfile -File bench/prepare-loopback.ps1
node bench/loopback.cjs > target/local-transport-bench/loopback.json
node bench/offline-startup.cjs .\target\release\ytdlm.exe > target/local-transport-bench/startup.json
```

If the release CLI isn't built yet, run `cargo build --locked --release
--workspace --all-features --offline` before measuring. No builds or other
resource-heavy work should run during timing. `prepare-loopback.ps1` adds its
tests only to a fresh ignored `target` snapshot. On repeat, use the existing
test executable or pass `-RunDir` with a new output directory; then provide its
`benchmark-binary.txt` contents as the first argument to `loopback.cjs`.

For the machine where the Windows GNU/Zig release already exists, the test
snapshot uses the same portable linker. These variables are scoped to the shell:

```powershell
$zig = "$PWD\target\portable-tools\zig-x86_64-windows-0.17.1"
$env:PATH = "$PWD\target\portable-tools\bin;$zig;$env:PATH"
$env:CC = "$zig\zig-cc-wrapper.exe"
$env:AR = "$zig\zig-ar-wrapper.exe"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $env:CC
$env:ZIG_GLOBAL_CACHE_DIR = "$PWD\target\zig-global-cache"
$env:ZIG_LOCAL_CACHE_DIR = "$PWD\target\zig-local-cache"
pwsh -NoProfile -File bench/prepare-loopback.ps1 -Toolchain stable-gnu
node bench/loopback.cjs > target/local-transport-bench/loopback.json
node bench/offline-startup.cjs .\target\astra-optimized\release\ytdlm.exe > target/local-transport-bench/startup.json
```

A single-depth replay may be selected with `node bench/loopback.cjs <test-binary> 4`
or `6`. The test binary uses guarded loopback-only fixture URLs, explicit loopback
listening and disables proxies. No production source/build is changed.

## Verified reference run (Windows x64, 2026-12-16)

Node v24.18.0, JavaScript 1.1.1, Rust 2.0.0 (`rustc 1.100.1`, release Windows GNU/Zig 0.17.1).
Each of the 32 completed files was **10,250,987 bytes**, SHA-256 `1e27fe77bbd11f273072081a36188c815f3204cf0099ebc6c030060fa4d42bf0`.

| Comparable local control | JavaScript | Rust |
|---|---:|---:|
| Start, `--version`, median / p95 | 56.463 / 65.241 ms | 20.729 / 27.730 ms |
| Gateway Health, first request (one observation each) | 3.050 ms | 1.312 ms |
| Gateway Health, keep-alive median (5 each) | 0.339 ms | 0.170 ms |

### Local synthetic media, six streams and eight files per engine per group

| Rust depth | Operation | JavaScript (serial) | Rust |
|---:|---|---:|---:|
| 4 | First initialization event, median | 20.785 ms | 42.215 ms |
| 4 | Stream through EOF, median | 2.488 s | 0.910 s |
| 4 | After first Cluster, median | 4.150 MB/s | 11.828 MB/s |
| 4 | Complete file, median / slowest | 2.453 / 3.275 s | 0.924 / 0.942 s |
| 6 | First initialization event, median | 31.948 ms | 43.549 ms |
| 6 | Stream through EOF, median | 2.537 s | 0.626 s |
| 6 | After first Cluster, median | 4.072 MB/s | 17.721 MB/s |
| 6 | Complete file, median / slowest | 2.557 / 2.805 s | 0.639 / 0.680 s |

In this fixture Rust started emitting audio initialization later, but finished transmission and file output earlier. The synthetic comparison includes Rust's actual request lookahead against the JavaScript serial benchmark adapter. Raw per-trial values, received-byte integrity, and observed concurrency are in `target/local-transport-bench/loopback.json`; startup timings are in `target/local-transport-bench/startup.json`.

