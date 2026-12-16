# Performance benchmark

[Full Turkish benchmark report, reproducibility and measurement scope](PERFORMANCE_SUITE_TR.md).

For deterministic local Rust vs JavaScript measurements without a live service, see [offline benchmarks](OFFLINE.md).

`performance.ps1` compares the JavaScript CLI with the native Rust CLI on the
same Windows host. It exercises metadata lookup, search, command-line streaming,
file download, and the HTTP gateway.

## Run

Build the optimized Rust CLI first:

```powershell
cargo build --release --workspace --all-features
```

Then run five paired CLI samples, three complete downloads, and three gateway
request repetitions per implementation:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\bench\performance.ps1 `
  -Mode Both `
  -Iterations 5 `
  -DownloadIterations 3 `
  -GatewayIterations 3 `
  -StreamSeconds 5 `
  -OutputPath .\target\performance.json
```

The default target is the public Big Buck Bunny video (`aqz-KE-bpKQ`), audio
format 251, anonymous access, and normal playback speed. To measure another
video or speed, pass `-Target <video-id>` or `-Speed 1.25`. Use
`-Mode JavaScript` to collect a JavaScript-only baseline before the Rust binary
is available. `-RustBinary` selects a non-default Rust executable path.
`-SabrPipelineDepth` sets the maximum number of pending Rust SABR requests
(1–6, default 6); depth 1 uses serial requests.
For each benchmark invocation, the harness gives Rust a temporary cache shared
by its subprocesses. The first warm-up populates it, and the harness removes it
afterward so results do not depend on the user's cache contents.

To compare the SABR pipeline depths under the same harness, run each value and
save a separate report:

```powershell
foreach ($depth in 3, 4, 5, 6) {
  .\bench\performance.ps1 -Mode Both -Iterations 3 -DownloadIterations 8 `
    -GatewayIterations 6 -StreamSeconds 15 -SabrPipelineDepth $depth `
    -OutputPath ".\target\pipeline-depth-$depth.json"
}
```

Compare complete downloads, post-Cluster stream rate, retry/error counts, and
the slowest observations. Every report records its selected depth. Keep a depth
only when repeated runs improve transfer time without changing output hashes or
causing more retries.

The script requires PowerShell, Node.js, and (for `-Mode Both`) the optimized
Rust executable. It needs an internet connection to YouTube. FFmpeg is optional;
the report records whether `ffmpeg.exe` is on `PATH`. The default speed of 1.0
does not require FFmpeg.

For the larger comparison, use `-Iterations 12 -DownloadIterations 12
-GatewayIterations 6 -StreamSeconds 15`. The window is an upper bound. A stream
that reaches EOF earlier uses its actual elapsed time. Check
`terminated_at_window` before comparing full streams with capped samples.
The reader waits for data or a timeout between reads. Older reports used a
fixed sleep after each read, which could limit throughput on the stdout pipe.

## Measurements

- `info` and `search`: end-to-end wall time, process CPU time, peak working set,
  and output size.
- `startup`: process start and `--version` response time without a network
  request, plus CPU time and peak working set.
- `stream`: time to the first body read and first WebM Cluster marker, bytes
  received during the fixed window, throughput from process start and after the
  first Cluster, CPU time, and peak working set. The harness intentionally stops
  the stream at the end of the window; a nonzero exit code in this scenario is
  expected and is recorded as `terminated_at_window: true`.
- `download`: end-to-end time, exact output size, average throughput, CPU time,
  peak working set, and a SHA-256 checksum to confirm repeated downloads match.
  Temporary media files are deleted after the run.
- `gateway`: startup time until `/health` succeeds, each `/health` and `/info`
  request time, `/stream` response-header and first-body-read time, CPU time,
  and peak working set. The gateway stream metric is time to its initial body
  bytes, not a full stream or download. The JSON keeps raw request times and
  reports their medians. Repeated `/info` calls may use an implementation's
  in-process cache, so inspect the first request separately from warm requests.

Each implementation gets one warm-up. With `-Mode Both`, paired CLI samples
alternate which implementation runs first. Wall times include process startup,
network activity, and YouTube response time. The script reports medians for CLI
scenarios and raw per-request gateway times. Run it more than once and on the
same network and power conditions before drawing conclusions from small gaps.
CLI scenario medians and gateway request medians are reported separately; gateway
startup, CPU, and memory are one measurement per process. The summary also
records maximum elapsed times and minimum transfer rates. These are the slowest
observed samples, and may come from different runs for each metric.

Results are written as JSON to `-OutputPath`; the default `.\target` location is
ignored by Git. Without `-OutputPath`, the script prints the full JSON report to
stdout after the summary table. In `-Mode Both`, the JSON includes Rust/JavaScript
latency, throughput, CPU, and memory deltas and ratios, plus download size and
SHA-256 equality checks. A positive `percent_change` means the Rust number is
higher; for latency and memory that is worse, while for throughput it is better.
