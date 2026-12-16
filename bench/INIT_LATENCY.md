# Paired first useful WebM benchmark

The earlier loopback table is historical. It timed JavaScript inside the
fixture process and Rust in a separate process. The JavaScript adapter sent
an empty POST and timed inside its init callback, while Rust returned the
whole first decoded batch. This harness makes those conditions comparable.

The localhost server and the two clients run in **separate processes**.
JavaScript uses the existing demux/assembler and serial HTTP adapter; Rust
uses the real SABR session through its existing test-only loopback seam.
Both send the same synthetic first POST body (size and SHA-256 checked by
the fixture). The underlying audio frames are synthetic opaque bytes, so
this is not a decoding or playback-start measurement. No live service, credentials, player, redirect or visitor
requests are tested. No production endpoints, cache or code are modified.

## Method

- Depths 4 and 6, two warm-up pairs, then alternating JavaScript→Rust and
  Rust→JavaScript; engines never run a timed case concurrently.
- First-event measurements: 24 pairs per depth and condition. The timed
  request still reads the **entire** original ~106.9 kB first response, which
  contains the complete init and first Cluster. Only subsequent media
  requests are omitted in this diagnostic. Another six complete-stream
  pairs per depth check end-to-end lookup-free transfer of the same ~10 MB
  fixture and verify the resulting entire WebM file.
- **Cold** starts with a new connection; **warm** makes a small fixture GET
  beforehand. The server verifies the timed POST actually reuses the GET's
  socket for warm cases and does not for cold. Both start counting before
  session construction, but process startup, client construction and the
  warm-up GET are outside timing.
- **Paced** keeps the same programmed 12 ms delay before responding and 2 ms
  before the continuation. We record the actual server write times; on
  Windows, those waits can be longer than requested. The **unpaced
  control** removes only programmed waits, not bytes, validation,
  requests or processing from the first-response case.
- **First useful init** is the time at which the complete first batch has
  returned validated, consumable WebM initialization bytes. We also record
  the first complete Cluster. Before creating the report, every sample must
  match the expected init bytes and SHA-256, plus the first Cluster digest
  or the full seekable WebM digest. Nothing is emitted by parsing just a
  prefix of a potentially malformed UMP response.
- **Outside fixture** is client elapsed time minus server handler time through
  initiation of the final write. This residual includes client dispatch,
  TCP setup/reuse, delivery and parser overhead; it is not a CPU profile.
- **Complete** measures through transport EOF and assembly, not durable file
  output or process startup. Timed transfer does not include the subsequent
  remux/verification. Full-stream p95 at n=6 is the observed maximum.
- Median and nearest-rank p95 are computed from raw samples. The paired
  difference uses Rust minus JavaScript for each sequential pair.

[Node.js timer guarantees](https://nodejs.org/api/timers.html#settimeoutcallback-delay-args)
do not promise exact callback timing. On the machine under test the old
Rust trace often recorded the fixture's nominal 12 ms first delay taking
about 24–25 ms and its 2 ms continuation taking about 15–16 ms. This was
observed before the first response could be fully received or demultiplexed.

## Reproduce

Build the isolated fixture release worker with `bench/prepare-loopback.ps1`
and the same toolchain as the project; see [LOOPBACK.md](LOOPBACK.md) for the
Windows MSVC/native or portable GNU/Zig commands. Then:

```powershell
$bin = (Get-Content target/local-transport-bench/benchmark-binary.txt -Raw).Trim()
node bench/init-latency.cjs $bin > target/local-transport-bench/init-latency.json
```

Append `--smoke` to check briefly without collecting report-quality timings.
Run without competing builds or benchmark jobs. These are localhost fixture
measurements, not production provider startup, CLI streaming, Gateway
startup or codec playback.

## Verified results: Windows Ryzen 5 5600, Node 24.18.0 and Rust release 1.100.1

**First useful init, median / p95 in ms**

| Rust depth | Setup | Pairs | JS | Rust | Rust−JS paired median |
|---:|---|---:|---:|---:|---:|
| 4 | Unpaced warm (diagnostic) | 24 | 0.840 / 1.330 | 0.430 / 0.600 | -0.403 |
| 4 | Paced new TCP | 24 | 31.457 / 38.441 | 31.133 / 33.726 | -0.402 |
| 4 | Paced warm TCP | 24 | 30.736 / 38.658 | 30.627 / 32.610 | -0.321 |
| 4 | Paced full stream (first batch) | 6 | 35.282 / 45.064 | 35.203 / 41.119 | -2.375 |
| 6 | Unpaced warm (diagnostic) | 24 | 0.759 / 0.992 | 0.347 / 0.427 | -0.389 |
| 6 | Paced new TCP | 24 | 31.980 / 39.565 | 31.299 / 51.082 | -0.279 |
| 6 | Paced warm TCP | 24 | 31.106 / 44.377 | 31.408 / 39.252 | -0.371 |
| 6 | Paced full stream (first batch) | 6 | 30.104 / 41.424 | 40.448 / 52.381 | 8.925 |

**Complete transport and assembly, median / observed maximum in s**

| Rust depth | JS | Rust |
|---:|---:|---:|
| 4 | 3.170 / 3.255 | 0.884 / 0.894 |
| 6 | 3.213 / 3.325 | 0.635 / 0.648 |

All 312 measured samples had exactly 50 initialization bytes with SHA-256 `842d51fe97d9a66fd29f7b4d643819b6da1dbd87d788cb1e6dc122c58af84baf`. All 24 complete streams verified the identical 10,250,987-byte remuxed WebM, SHA-256 `1e27fe77bbd11f273072081a36188c815f3204cf0099ebc6c030060fa4d42bf0`.

In paced warm-Rust depth 4 trials the fixture's median time through the
final write was 30.296 ms, for a 30.627 ms median init time. The measured
per-sample residual median was 0.287 ms Rust vs 0.772 ms JavaScript.
Depth 6 showed a similar residual (0.269 / 0.744 ms), but the paced init
median was slightly worse for Rust and the cold p95 was worse. Do not
infer a consistently large paced-init advantage: the fixture determines
nearly all of that wait. Without programmed pacing, the existing Rust
pipeline finished first-init processing about 49–54% sooner in this
workload. The previous apparent 2× Rust penalty did not reproduce with
balanced instrumentation. The speed of a live provider is unmeasured.

The first complete Cluster was returned in the same batch and at the same
timestamp as the init in every sample. The two largest paced cold Rust depth-6
observations were 51.457 and 51.082 ms end to end, of which 50.792 and 49.520 ms
were already spent inside the fixture before the final write. The traces of the
original benchmark left only 0.05–0.75 ms (median 0.22 ms) outside the Rust
request-to-EOF span for setup, validation, parsing and hand-off. There was no
measurable case for changing production code or publishing an unchecked prefix.
The unchanged production release passed 145 tests and rebuilt successfully.
