# Rust and JavaScript performance

## Video-filtered TVHTML5 search and HTTP/3 (2026-12-16)

After the `ring` provider change, search had the smallest margin (20.3% lower in the 12-pair run):
every fresh CLI search still opened a new TCP + TLS + HTTP/2 connection and downloaded a large,
unfiltered search response. Three changes addressed those costs: a video-filtered TVHTML5 search
request, an HTTP/3 (QUIC) transport for search, and a gateway prewarm that sends one cheap request
over the new QUIC connection.

### TVHTML5 search with the video filter

Search requests now use the TVHTML5 Innertube client with the video filter `params=EgIQAQ%3D%3D`,
which returns only videos. Without the filter, TVHTML5 returns shelves, shorts, playlists, and
channels: the response for `Big Buck Bunny Blender` was 516 KB decoded (31 KB brotli) and headers
arrived after 637 ms (median of four warm HTTP/2 requests in one session). With the filter the
response is 57 KB decoded (6.1 KB brotli) and headers arrive after 404 ms. The 20 returned videos
matched the JavaScript WEB results in the observed sample (first entries `aqz-KE-bpKQ`,
`YE7VzlLtp-4`, `f7NwyBnIRTE`). Rust parses TVHTML5 `lockupViewModel` entries and keeps the legacy
`videoRenderer` walker as a fallback for older responses and the mock servers used by tests.

| Warm HTTP/2 search variant (same session) | Headers median | Decoded / brotli |
| --- | ---: | ---: |
| TVHTML5 (no filter) | 637 ms | 516 KB / 31 KB |
| TVHTML5 + video filter | 404 ms | 57 KB / 6.1 KB |
| TVHTML5_SIMPLY_EMBEDDED_PLAYER + video filter | 416 ms | 42 KB / 5.9 KB |
| WEB (JavaScript client, no filter) | 550 ms | 472 KB / 31 KB |
| WEB + video filter | 405 ms | 277 KB / 21 KB |
| MWEB (no filter) | 426 ms | 178 KB / 18 KB |

### HTTP/3 transport and connection warm-up

A fresh QUIC connection combines the transport and TLS handshakes, so a cold CLI search reaches
YouTube's application layer about 100 ms sooner than TCP + TLS + HTTP/2:

- A raw fresh-process HTTP/1.1 probe spent ~5 ms on DNS, ~28 ms on TCP, ~60 ms on the TLS 1.3
  handshake, and then 355–465 ms waiting for filtered search headers. A fresh HTTP/3 probe took
  349–438 ms in total from DNS lookup through body (62–102 ms of that was connection setup
  including DNS), with a 5.6 KB brotli body.
- In eight paired fresh-process `reqwest` probes, HTTP/1.1 wall medians were 545 ms versus 576 ms
  for HTTP/2.
- With the same binary and `YTDLM_DISABLE_HTTP3=1` to force the old path, eight paired CLI search
  runs measured a 519.2 ms median over HTTP/3 versus 630.3 ms over HTTP/2 (about 111 ms saved).

`sdks/rust/src/http3.rs` builds a `quinn` endpoint with ALPN `h3`, verifies certificates through
`rustls-platform-verifier`, and sends Innertube JSON POSTs with `h3`/`h3-quinn`. It keeps one
connection per process, multiplexes requests, and falls back to the existing `reqwest` HTTP/2
client if the QUIC connection does not finish within a 500 ms connect budget, if a request fails
or exceeds 3 s, or if UDP is blocked; a failure pauses HTTP/3 attempts for 15 s.
`YTDLM_DISABLE_HTTP3=1` opts out entirely.

The TV player request deliberately stays on HTTP/2. Sending it over HTTP/3 worked, but YouTube
then returned a `serverAbrStreamingUrl` pinned to a slower googlevideo edge: traced downloads
with the HTTP/3 player path always got `rr1---sn-bpcpgoxu-pnul.googlevideo.com` (first SABR
request 207 ms elapsed, later requests 30–100 ms), while the HTTP/2 player path got
`rr8---sn-u0g3uxax3-pnues.googlevideo.com` (first SABR request 118–133 ms). In a 4-pair A/B run
that made stream rate-after-Cluster 6.47 MB/s on the HTTP/3 path versus 7.82 MB/s on HTTP/2 and
downloads 2,184 ms versus 1,853 ms. After moving only the player fetch back to HTTP/2 (search
still on HTTP/3), the same A/B measured 8.37 versus 8.33 MB/s and 1,856 versus 1,777 ms, i.e. the
stream regression disappeared.

Gateway prewarming opens the QUIC connection and sends one `GET /generate_204` over it (in
parallel with the existing HTTP/2 warm-up). The first request on a brand-new HTTP/3 connection
took noticeably longer than later ones; in five paired fresh-gateway runs the first search after
a warm-up request had a 377.9 ms median versus 427.8 ms without it.

### Final 12-pair comparison

This run uses Windows x64, guest audio format 251 for `aqz-KE-bpKQ` at normal speed, Node.js
22.23.4, rustc 1.100.1, and the optimized `x86_64-pc-windows-gnu` build made with portable Zig
0.17.1. Each implementation had one warm-up; 12 fresh-process pairs alternated which ran first
for startup, info, search, and stream (5 s window); each implementation also ran four complete
downloads, and the gateway was started once per implementation with six sequential requests per
route. Rust used an isolated temporary cache shared across its subprocesses, and the SABR
pipeline depth was 6.

| CLI workload | JavaScript median / slowest | Rust median / slowest | Rust vs JavaScript median |
| --- | ---: | ---: | ---: |
| Process startup | 80.64 / 86.27 ms | 26.64 / 29.23 ms | 67.0% lower |
| Info | 714.44 / 886.42 ms | 306.57 / 419.51 ms | 57.1% lower |
| Search | 939.22 / 1,279.33 ms | 499.90 / 622.77 ms | 46.8% lower |
| Stream first byte | 834.84 / 1,206.57 ms | 462.27 / 518.61 ms | 44.6% lower |
| First WebM Cluster | 837.36 / 1,208.73 ms | 464.20 / 520.57 ms | 44.6% lower |
| Full stream to the 5 s window | 3.183 / 4.967 s | 1.705 / 1.866 s | 46.4% lower |
| Rate after first Cluster, median | 4.34 MB/s | 8.17 MB/s | 88.3% higher |
| Rate after first Cluster, slowest sample | 2.45 MB/s | 7.30 MB/s | 2.98× higher |
| Complete 10,206,674-byte download (4 each) | 3.365 / 3.521 s | 1.742 / 1.856 s | 48.2% lower |

All eight downloads had the same 10,206,674-byte size and SHA-256
`f3c47ce00a91c2b4bb558f8b5c5927175ff1f70564a9f58f3f68f2a170d62c4c`. Search samples ranged from
860 to 1,279 ms in JavaScript and from 396 to 623 ms in Rust; eight of the twelve Rust samples
were 396–507 ms. Median search CPU was 210.94 ms in JavaScript versus 46.88 ms in Rust, and Rust
used less median CPU and 41–95% less peak working set in every workload.

Dedicated paired CLI search runs (fresh process, paired order, 8 samples each) measured
1,095.7 ms JavaScript versus 518.1 ms Rust (52.7% lower) in one window and 1,031.1 ms versus
519.6 ms (49.6% lower) in another. A traced Rust search request took 480–535 ms over HTTP/3,
downloaded 56–58 KB decoded (5.6 KB brotli), parsed JSON in about 0.5 ms, and collected five
results in about 20 µs.

### Gateway

| Route measurement (6 sequential requests) | JavaScript | Rust |
| --- | ---: | ---: |
| Startup until first healthy `/health` | 528.32 ms | 506.89 ms |
| `/health` median | 0.50 ms | 0.18 ms |
| `/info` median (Rust first request) | 177.60 ms (first 661.10 ms) | 0.22 ms (first 142.40 ms, then cached) |
| `/search` median (Rust first request) | 651.36 ms (first 700.89 ms) | 0.18 ms (first 438.63 ms, then cached) |
| `/stream` response headers median | 237.69 ms | 7.15 ms |
| `/stream` first body read median | 237.76 ms | 127.59 ms |
| Gateway process CPU at end | 718.75 ms | 375.00 ms |
| Gateway peak working set | 93.13 MiB | 61.60 MiB |

In a dedicated six-pair fresh-gateway probe (start server, poll `/health`, request `/health`,
`/info`, then `/search`), the first search took a 709.8 ms median in JavaScript (539–1,284 ms)
versus 380.3 ms in Rust (336–452 ms), 46.4% lower; JavaScript repeated searches took 525–704 ms
while Rust answered cached repeats in 0.3–0.6 ms. The first gateway search is now bounded by
YouTube's 330–430 ms search response time on a warm HTTP/3 connection. HTTP/3 also cut the first
gateway `/info` from 661.10 ms in JavaScript to 142.40 ms in Rust.

The complete per-sample report is
[here](performance-results/2026-12-16-http3-search.json). The earlier ring-provider report remains
at [2026-12-16-ring-provider-12.json](performance-results/2026-12-16-ring-provider-12.json). The
benchmark guide is in [bench/README.md](../bench/README.md).

## TLS crypto provider and final 12-pair comparison (2026-12-16)

The remaining cold-start gap was in TLS setup rather than in JSON handling or HTTP/2. A
fresh-process probe against `https://www.youtube.com/generate_204` measured the first TLS
handshake at 338–386 ms with rustls's `aws-lc-rs` provider versus 64–87 ms with `ring` (four
fresh processes each). Every short-lived CLI command or gateway startup pays this cost once,
which explained why cold CLI `search` had stayed slightly behind JavaScript even though its
local request setup, parsing, and collection took only a few milliseconds.

Rust now installs rustls's `ring` provider before building any HTTPS client
(`ensure_crypto_provider`). The reqwest `rustls` feature remains enabled, so other reqwest
users in the same binary still have a default provider; the installed global default selects
`ring` for the clients ytdlm builds. This removed roughly 250–300 ms from the first HTTPS
request of every fresh process. The SABR reader also now re-enables lookahead after a single
speculative mismatch recovers through a serial request, and only keeps the session serial
after three consecutive speculative failures; previously one mismatch disabled lookahead for
the rest of the track.

This paired Windows x64 run uses guest audio format 251 for `aqz-KE-bpKQ` at normal speed,
Node.js 22.23.4, rustc 1.100.1, and an optimized Rust build for `x86_64-pc-windows-gnu` made
with portable Zig 0.17.1. Each implementation had one warm-up; 12 fresh-process pairs alternated
which ran first. Rust used an isolated temporary cache shared across its subprocesses, and the
SABR pipeline depth was 6.

| CLI workload | JavaScript median / slowest | Rust median / slowest | Rust vs JavaScript median |
| --- | ---: | ---: | ---: |
| Process startup | 78 / 85 ms | 26 / 31 ms | 66.8% lower |
| Info | 734 / 819 ms | 328 / 438 ms | 55.3% lower |
| Search | 988 / 1,151 ms | 788 / 1,626 ms | 20.3% lower |
| Stream first byte | 884 / 982 ms | 434 / 480 ms | 50.9% lower |
| First WebM Cluster | 886 / 984 ms | 436 / 483 ms | 50.8% lower |
| Full stream to EOF | 3.243 / 5.384 s | 1.668 / 1.790 s | 48.6% lower |
| Rate after first Cluster, median | 4.36 MB/s | 8.25 MB/s | 89.0% higher |
| Rate after first Cluster, slowest sample | 2.30 MB/s | 7.54 MB/s | 3.28× higher |
| Complete 10,206,674-byte download | 3.290 / 3.434 s | 1.869 / 2.947 s | 43.2% lower |

All 24 complete downloads had the same 10,206,674-byte size and SHA-256:
`f3c47ce00a91c2b4bb558f8b5c5927175ff1f70564a9f58f3f68f2a170d62c4c`. Rust used less median CPU
in every workload and 41–95% less peak working set. Eleven of the twelve Rust search samples
were 719–916 ms; one sample took 1,626 ms while its CPU time stayed at 62.5 ms, consistent with
a slower YouTube response rather than local work. JavaScript search samples were 922–1,151 ms
with 172–266 ms CPU; Rust search CPU was 47–94 ms.

### Gateway

Each gateway was started once; request latencies are medians across six sequential requests.

| Route measurement | JavaScript | Rust |
| --- | ---: | ---: |
| Startup until first healthy `/health` | 539.58 ms | 513.60 ms |
| `/health` median | 0.50 ms | 0.12 ms |
| `/info` median | 208.88 ms | 0.16 ms (first 164.91 ms, then cached) |
| Repeated identical `/search` median | 675.04 ms | 0.20 ms (first 694.05 ms, then cached) |
| `/stream` response headers median | 227.48 ms | 8.38 ms |
| `/stream` first body read median | 227.54 ms | 132.72 ms |
| Gateway process CPU at end | 671.88 ms | 359.38 ms |
| Gateway peak working set | 93.78 MiB | 60.15 MiB |

The complete per-sample report is
[here](performance-results/2026-12-16-ring-provider-12.json). The benchmark guide is in
[bench/README.md](../bench/README.md).

### Search follow-up

Two search-specific changes were measured after the 12-pair run above. First, fresh CLI processes
previously checked only the in-memory visitor pool before searching, so a warm disk visitor file
was ignored and the first request was sent without `visitorData`; an empty or rejected response
then triggered a second request after loading a visitor. Search now reads the disk-cached guest
visitor (under 1 ms) and sends it on the first request, refreshing once if YouTube rejects it.

In a dedicated 12-pair CLI search comparison with a warmed shared cache, JavaScript measured a
858.7 ms median (748–928 ms range) and Rust measured 641.3 ms (569–774 ms), 25.4% lower. Every
Rust sample was faster than the JavaScript median. This run and the full table above were taken
under different network conditions, so compare the two Rust/JavaScript pairs rather than the
absolute milliseconds across runs.

Second, gateway prewarming now also opens and pools the main HTTP connection with a lightweight
`/generate_204` request. The first `/search` through a freshly started gateway previously paid a
new TLS handshake (694 ms in the full run above); after the change it measured 511–554 ms across
three fresh starts versus 718–800 ms for JavaScript, and repeated identical searches took
0.30–0.66 ms from the in-process cache.

Search variants were also compared directly: sending a visitor versus no visitor differed by
about 15 ms in paired fresh-process samples, and HTTP/1.1 versus HTTP/2 or additional browser
headers stayed within network noise.

### Default-format overlap

The harness passes `--format 251 --guest`, which uses the cacheable guest path where QuickJS
preparation already runs alongside the TV player request. A timestamped trace of the default
command (`ytdlm download aqz-KE-bpKQ`) showed the other path — automatic format selection —
serializing the two waits: QuickJS preparation took about 268 ms, and only then did the TV
player request start. In four paired first-byte probes of `ytdlm stream aqz-KE-bpKQ --quiet
--output -`, the default command had a 704 ms median versus 468 ms for explicit
`--format 251 --guest`.

`resolve_context_inner` now runs player preparation concurrently with token lookup and the TV
player/guest request for every format path. After the change, the same four-pair probe measured
a 436 ms median for the default command and 446 ms for the explicit guest format, so default
CLI playback now matches the explicitly tuned path. The traced default download reached its
first SABR response at 336 ms instead of 634 ms.

### Other profiling findings

- **SABR pipeline utilization:** In traced downloads the reader averaged 3.8–4.4 requests in
  flight out of the depth-6 limit, with only about 2 ms with zero requests in flight. The
  time at concurrency 1 (260–383 ms) is the serial initialization and first-segment cadence
  discovery; steady state spends most of its time at 5–6 concurrent requests, with zero retries
  and zero lookahead fallbacks. An eight-download A/B check of depth 6 versus depth 8 measured
  medians of 2,042 ms and 2,075 ms; both depths saw occasional server-side outliers, so depth 6
  remains the default.
- **Search early termination:** the first `videoRenderer` result appears at roughly 89% of the
  ~276 KB search response body, so aborting the download after collecting results would skip
  only about 11% of the body and save at most a few milliseconds. The body read (11–25 ms) and
  JSON parse (2–3 ms) are already small compared with the 600–700 ms response-header wait.
- **Gateway readiness:** the harness-reported ~514 ms startup is dominated by its .NET
  `HttpClient` retry loop. A direct 5 ms health probe measured the Rust listener ready in
  25–36 ms across four fresh starts.
- **Remaining cold-start costs:** `info` is ~260 ms of TV player response headers plus ~4 ms of
  body/JSON work and ~25 ms of process startup; cached player/visitor files load in under 1 ms.
  Stream first byte adds ~5–7 ms of SABR URL deciphering and ~65–100 ms for the first
  googlevideo SABR request on a fresh TLS connection. These are network and YouTube response
  costs rather than local compute.

## Earlier follow-up (2026-12-16): search cache, pipeline depth, gateway readiness

Before the TLS provider change, the 12-pair CLI run below was the complete end-to-end
comparison. Profiling had isolated three costs in long-lived processes and the SABR pipeline:

- **Repeated search in a long-lived process:** Rust now keeps up to 64 normalized query/limit results in a process-local cache for 15 seconds. Concurrent identical misses share one request. In the six-request gateway probe, Rust's first search took 536.57 ms; the next five same-query hits took 0.16–0.35 ms. The six-call median was 0.26 ms versus 622.49 ms for JavaScript, whose six calls all reached YouTube. This is a warm-repeat result, not a cold-search comparison: a single fresh CLI sample was 926.87 ms in Rust and 920.05 ms in JavaScript. The root-cause trace measured 36–42 µs to set up the request, 960–1,066 ms waiting for HTTP/2 response headers, 29–72 ms reading the body, 3.0–4.2 ms parsing JSON, and under 0.12 ms collecting five results. That places the cold-search gap in the remote response wait rather than local JSON traversal ([raw trace](performance-results/2026-12-16-search-trace.txt)). The full 12-pair follow-up could not complete because YouTube returned its bot-verification page during JavaScript warm-up.
- **SABR download pipeline depth:** Eight complete downloads per depth were compared. Depth 6 lowered the Rust median from 2.119 s at depth 4 to 2.092 s and its slowest sample from 2.698 s to 2.448 s. The JavaScript medians in those separate runs were 3.726 s and 3.768 s, so depth 6 was 44.5% faster by median. Depth 8 lowered Rust's median slightly further to 2.058 s, but its slowest sample rose to 7.512 s; it was rejected for that tail. Every download matched the expected size and SHA-256. The default is now depth 6, the best balanced setting in these samples.
- **Gateway readiness:** The CLI used to wait for media-engine prewarming before opening its HTTP listener. It now binds first and warms the engine in the background, with a three-second bound. A local health probe against the updated release binary became ready in 108.61 ms with the disk cache populated. This was one local measurement, not a paired JavaScript comparison.
- **First stream data:** The Rust disk-cache fix means a fresh process can load the player context and guest visitor data in under 1 ms combined when the cache is warm. The remaining delay is the YouTube TV player response and media server's first response, which vary with network/server latency. The six-call gateway probe measured Rust's first stream chunk at 125.25 ms versus 280.21 ms for JavaScript (55.3% lower). The prior 12-pair fresh-process CLI comparison only showed 9.6% lower first-byte latency for Rust (703 vs. 777 ms). Gateway playback had already resolved the video context; these are different warm/cold paths.
- **Info:** The complete fresh-process CLI comparison showed Rust 12.7% lower median latency (580 vs. 664 ms). In the gateway probe, Rust's first `/info` took 141.99 ms and its repeated cached calls took 0.18–0.27 ms; the six-call median was 0.26 ms versus 171.92 ms for JavaScript.

The raw pipeline sweeps are [depth 4](performance-results/2026-12-16-pipeline-depth4-wide-sweep.json), [depth 6](performance-results/2026-12-16-pipeline-depth6-wide-sweep.json), and [depth 8](performance-results/2026-12-16-pipeline-depth8-wide-sweep.json). The gateway probe is [here](performance-results/2026-12-16-search-cache-gateway.json). The results support more than 50% lower latency for repeated cached gateway search, warm gateway info, and the measured first gateway stream chunk. They do not show a 50% improvement for cold CLI search or first-byte streaming; those paths remain dominated by YouTube response time. No setting can guarantee a fixed percentage across changing network conditions.

## Cache-corrected 12-sample CLI comparison (2026-12-16; captured at depth 4)

This paired Windows x64 run uses guest audio format 251 for aqz-KE-bpKQ at normal speed, Node.js 24.18.0, rustc 1.100.1, and an optimized Rust build for x86_64-pc-windows-gnu made with portable Zig 0.17.1. It requires no C++ Build Tools. Each implementation had one warm-up; 12 fresh-process pairs alternated which ran first. The Rust benchmark used an isolated temporary player cache shared across its child processes, so the results do not depend on stale files in the user's cache.

| CLI workload | JavaScript median / slowest | Rust median / slowest | Rust vs JavaScript median |
| --- | ---: | ---: | ---: |
| Process startup | 64 / 75 ms | 20 / 22 ms | 69.6% lower |
| Info | 664 / 803 ms | 580 / 634 ms | 12.7% lower |
| Search | 925 / 1,096 ms | 968 / 1,231 ms | 4.6% higher |
| Stream first byte | 777 / 868 ms | 703 / 773 ms | 9.6% lower |
| First WebM Cluster | 779 / 869 ms | 704 / 775 ms | 9.6% lower |
| Full stream to EOF | 3.462 / 5.440 s | 2.088 / 2.133 s | 39.7% lower |
| Rate after first Cluster, median | 3.82 MB/s | 7.49 MB/s | 96.1% higher |
| Rate after first Cluster, slowest sample | 2.18 MB/s | 7.23 MB/s | 3.31x higher |
| Complete 10,206,674-byte download | 3.373 / 3.526 s | 2.165 / 2.324 s | 35.8% lower |

The Rust SABR reader learns the server segment cadence and allows requests in flight, then validates timestamps and emits media in order. If a predicted request does not match, it retries sequentially. This 12-sample report captured the depth-4 setting. The follow-up depth sweep above compares depths 4, 6, and 8 and documents why depth 6 is now the default.

All 24 complete downloads had the same 10,206,674-byte size and SHA-256: f3c47ce00a91c2b4bb558f8b5c5927175ff1f70564a9f58f3f68f2a170d62c4c. Rust's median peak working set during downloads was 54.14 MiB versus 101.56 MiB for JavaScript. Rust used about 10% more process CPU time during full downloads despite finishing 35.8% sooner. Search was 42 ms slower in the fresh-process CLI samples, while repeated search through the long-lived gateway was 5.3% faster in Rust (559 ms vs. 591 ms). Four fresh-process traces measured search request setup at 36-42 microseconds, the wait for HTTP/2 response headers at 960-1,066 ms, body reading at 29-72 ms, parsing the 442-478 KB JSON body at 3.0-4.2 ms, and collecting five results in under 0.12 ms. The delay is almost entirely the response-header wait. The raw [search trace](performance-results/2026-12-16-search-trace.txt) records all four samples.

The warm gateway search median was 559 ms in Rust and 591 ms in JavaScript. Rust gateway /info took 0.18 ms median vs. 233 ms for JavaScript, and its first /stream body arrived in 124 ms vs. 360 ms. Rust's gateway took 1,011 ms to become healthy vs. 528 ms for JavaScript in these single-startup observations; gateway startup is one measurement per process, not a 12-sample median.

### Cache and first-byte diagnosis

The old Windows cache writer ignored a rename failure when a destination already existed. An expired guest-visitor file therefore stayed stale, and fresh CLI processes repeated the visitor network request. The writer now replaces an existing cache file correctly. A cold trace measured player-hash discovery at 501 ms, player-script download at 208 ms, and the guest-visitor request at 82 ms (overlapped with other setup). In the next process, player context and visitor data loaded from disk in under 1 ms combined. The benchmark harness also sets a temporary, shared Rust cache explicitly, keeping cold setup separate from warm paired measurements. The remaining first-byte time includes YouTube and network response latency, which varied substantially across the diagnostic traces.

The [complete per-sample report](performance-results/2026-12-16-cache-fixed-depth4-12.json) includes raw timings, output hashes, CPU, memory, and gateway data. The [depth 3 check](performance-results/2026-12-16-pipeline-depth3-cache-check.json) had an eight-download Rust median of 2.500 s and slowest of 2.609 s; depth 4 measured 2.151 s and 2.325 s in that matching check. All 16 files matched size and SHA-256. The [benchmark guide](../bench/README.md) contains the command and measurement definitions.

## Prior SABR lookahead benchmark (2026-12-15)

This paired Windows x64 run uses the guest audio format 251 for `aqz-KE-bpKQ`, normal speed, Node.js 24.18.0, and rustc 1.100.1. Each CLI had one warm-up; 12 fresh-process pairs alternated run order. The Rust release binary was built for `x86_64-pc-windows-gnu` with portable Zig 0.17.1, without C++ Build Tools. The player and visitor disk caches were warm. All stream runs reached EOF before the 15-second cap.

The SABR path now learns the server's media-segment cadence, then keeps the current request and up to two following requests in flight. It validates each response against the expected timestamp, consumes responses in media order, and falls back to a serial retry when a prediction fails. This overlaps the repeated request waits measured in the earlier trace below.

| Scenario | JavaScript median / worst | Rust median / worst | Rust vs. JavaScript median |
| --- | ---: | ---: | ---: |
| Process startup | 71 / 125 ms | 23 / 33 ms | 67% lower |
| `info` | 760 / 949 ms | 562 / 882 ms | 26% lower |
| `search` | 1,045 / 1,146 ms | 1,082 / 1,355 ms | 3.5% higher |
| Stream first byte | 842 / 960 ms | 711 / 877 ms | 16% lower |
| Stream first WebM Cluster | 844 / 970 ms | 713 / 879 ms | 16% lower |
| Full stream to EOF | 3.802 / 5.660 s | 2.453 / 2.583 s | 35% lower |
| Rate after first Cluster, median | 3.47 MB/s | 5.97 MB/s | 72% higher |
| Rate after first Cluster, slowest sample | 2.18 MB/s | 5.73 MB/s | 2.63× higher |
| Complete 10,206,674-byte download | 3.768 / 4.988 s | 2.541 / 3.822 s | 33% lower |

Every one of the 24 complete downloads had the same byte count and SHA-256: `f3c47ce00a91c2b4bb558f8b5c5927175ff1f70564a9f58f3f68f2a170d62c4c`. Rust's median peak working set during full downloads was 54.24 MiB versus 98.95 MiB for JavaScript. Search is the one CLI median still slightly behind JavaScript; its worst sample was also slower, so that result needs separate investigation rather than a claim of across-the-board wins. Each implementation's slowest values are observed independently and include YouTube and network variation.

### Search latency trace

Four opt-in Rust traces split the search request into stages. The `send()`-to-response-headers phase took 905–1,171 ms over HTTP/2; reading the response body took 27–69 ms; JSON parsing took 3.17–3.86 ms; collecting five results took 0.06–0.09 ms. The headers phase includes connection/TLS setup and YouTube's response time, so these samples cannot separate those causes. The trace shows little opportunity in the current JSON traversal; a useful next measurement is repeated `/search` calls through the long-lived gateway, where the HTTP client can reuse its connection.

The complete per-sample JSON, including CPU, memory, gateway measurements, output hashes, and termination status, is [here](performance-results/2026-12-15-sabr-lookahead-12.json). The benchmark command and interpretation notes are in the [harness guide](../bench/README.md).

## Metadata overlap and download variance

The following sections preserve earlier diagnostic comparisons; the TLS-provider 12-pair run at the top is the current result.

This run uses fresh CLI processes with warmed disk caches on Windows. The Rust guest path starts oEmbed alongside the TV player request and waits for it only when the player omits title or author. The sequential fallback took 78–103 ms in the initial traces. The result was already available when needed in all five diagnostic downloads after the change.

| CLI median | JavaScript | Rust |
| --- | ---: | ---: |
| Info | 699.43 ms | 606.71 ms |
| Stream first output | 877.21 ms | 778.98 ms |
| Stream first WebM Cluster | 908.33 ms | 809.32 ms |
| Stream transfer after the first Cluster | 1.695 MB/s | 1.541 MB/s |
| Complete 10,206,674-byte download | 3,915.16 ms | 3,138.04 ms |

The earlier 3.33 s and 5.08 s Rust download medians came from separate runs. The phase trace reproduced two speeds with the same binary. Each transfer used 64 SABR requests with no retries. The fourth and fifth requests received headers in about 21–24 ms in fast sessions and 60–64 ms in slow sessions. Their full response times were about 32–35 ms and 72–75 ms, respectively. A roughly 40 ms wait repeated across the transfer accounts for most of the difference. Spooling took under 4 ms and finalizing took 37–85 ms across the traces. The measurements locate the delay before the response headers without separating server processing from network routing.

The final Rust downloads took 2.99, 3.14, and 3.27 s. Two of the five diagnostic sessions after metadata overlap still showed the slower SABR response times. All six files in the final comparison matched in byte count and SHA-256.

Set `YTDLM_PERF_TRACE=1` to log stage durations and SABR response sizes to stderr. The trace excludes URLs and visitor identifiers.

[Latest paired benchmark](performance-results/2026-12-15-metadata-overlap.json) · [Download phase measurements](performance-results/2026-12-15-download-phases.json)

## HTTP/2 and metadata connection reuse

Tracing located the main delay before SABR began. In the sampled runs the Rust TV player response headers arrived in 531–687 ms over HTTP/1.1 and 121–149 ms after enabling HTTP/2. The first SABR response still negotiated HTTP/1.1 and took about 120–142 ms to read. The transform took about 7–9 ms. These stage timings are separate diagnostic samples.

Reqwest now negotiates HTTP/2 where the server supports it. The oEmbed fallback for incomplete player metadata now shares the YouTube player connection pool. The following measurements use fresh CLI processes with warm Rust disk caches.

| Median | JavaScript | Rust with HTTP/2 | JavaScript | Rust with HTTP/2 and oEmbed pooling |
| --- | ---: | ---: | ---: | ---: |
| Info | 731.11 ms | 855.91 ms | 697.24 ms | 759.40 ms |
| Search | 1,015.79 ms | 1,073.87 ms | 1,028.02 ms | 1,117.90 ms |
| Stream first bytes | 864.91 ms | 951.84 ms | 866.95 ms | 901.06 ms |
| Stream first Cluster | 898.43 ms | 998.23 ms | 907.41 ms | 946.81 ms |
| Full download | 3.80 s | 3.33 s | 3.84 s | 5.08 s |

The first-byte gap narrowed from 164 ms in the previous follow-up to 87 ms with HTTP/2 and 34 ms in the final run. Final Rust throughput after the first Cluster was 8.1% higher. Info remained 62 ms slower. The final Rust downloads ranged from 3.35 to 5.13 s, and all six outputs matched in size and SHA-256. Each set of comparisons alternates JavaScript and Rust. Differences between sets also include changes in live network conditions.

[HTTP/2 raw benchmark](performance-results/2026-12-15-http2.json) · [Final raw benchmark](performance-results/2026-12-15-http2-oembed.json)

## Follow-up benchmark

The Rust CLI now reuses the anonymous visitor identifier for up to 10 minutes across local processes. It keeps the visitor ID in the player cache directory and fetches a fresh one if playback fails. Search opens a visitor request only if the initial search needs it. Guest media setup runs the TV player call alongside QuickJS preparation. Gateway warm-up overlaps visitor retrieval with engine setup.

The follow-up used the same Windows host, video, format, and sample counts as the earlier run below. Both implementations were warmed up. The CLI processes were fresh, and the Rust disk cache already contained the player metadata and anonymous visitor identifier.

| Scenario | JavaScript median | Rust median | Rust difference |
| --- | ---: | ---: | ---: |
| Process startup | 75.32 ms | 42.50 ms | 43.6% lower |
| Info | 727.80 ms | 801.74 ms | 10.2% higher |
| Search | 1,027.11 ms | 1,038.62 ms | 1.1% higher |
| Stream first output | 897.08 ms | 1,060.63 ms | 18.2% higher |
| Stream after first Cluster | 1.615 MB/s | 1.714 MB/s | 6.1% higher |
| Complete 10.2 MB download | 3,993.18 ms | 3,871.68 ms | 3.0% lower |
| Peak memory during download | 99.06 MiB | 53.56 MiB | 45.9% lower |
| Gateway ready, one startup each | 535.12 ms | 1,003.55 ms | 87.5% higher |
| Gateway stream first body read after info | 292.61 ms | 159.44 ms | 45.5% lower |

All six downloads matched in exact byte count and SHA-256. The direct Rust-to-Rust check alternated the builds across six pairs of info requests. The median dropped from 961.01 ms to 807.30 ms with the visitor cache, a 16.0% reduction. Each series includes live network variation. The measured stream still starts later in the Rust CLI.

[Follow-up raw benchmark](performance-results/2026-12-15-windows-x64-followup.json) · [Rust visitor cache comparison](performance-results/2026-12-15-visitor-cache-ab.json)

## Earlier benchmark

This report records the earlier paired run from 2026-12-15, after the player-context cache and
Brotli response support were added. It compares this project's JavaScript `ytdlm` CLI with its
native Rust CLI. Results cover one host, one public video, and one network session; they are a
reproducible snapshot, not a guarantee for other networks, videos, accounts, or formats.

## Environment and method

| Setting | Value |
| --- | --- |
| Host | Windows 11 x64, AMD Ryzen 5 5600, 12 logical processors |
| JavaScript | `@ytdlm/ytdlm` 1.1.1, Node.js 24.18.0 |
| Rust | ytdlm 2.0.0, rustc 1.100.1, optimized release build |
| Rust target | `x86_64-pc-windows-gnu` |
| Rust native build helper | Portable Zig 0.17.1; MSVC/C++ Build Tools were not installed |
| Target | `aqz-KE-bpKQ`, guest audio itag 251 |
| Speed / FFmpeg | 1.0 / unavailable (not needed at normal speed) |

The Rust CLI runs as a native executable and does not launch Node.js. Native dependencies were
compiled through Zig; this build did not require C++ Build Tools. The new Brotli decoder and its
dependencies are Rust crates.

Both CLIs received one warm-up. The harness then ran five paired CLI samples for startup, `info`,
`search`, and five-second streaming, alternating which implementation ran first. It downloaded the
complete file three times per implementation. Gateway measurements used one long-lived process per
implementation and three requests per route. CLI and gateway medians include process startup and
YouTube/network work; external network conditions affect them. The stream harness stops each
process after five seconds and measures both time to first output and transfer after the first WebM
Cluster.

Each CLI invocation was a fresh process, but the player's small persistent metadata cache and
player JavaScript disk cache were already populated. These are warm-disk-cache timings, not a first
run on a machine with an empty cache. The full raw results, including all samples, are in
[`performance-results/2026-12-15-windows-x64.json`](performance-results/2026-12-15-windows-x64.json).

## CLI latency and throughput

| Scenario | JavaScript median | Rust median | Rust vs. JavaScript |
| --- | ---: | ---: | ---: |
| `--version` response | 74.20 ms | 43.06 ms | 42.0% lower |
| `info` | 730.98 ms | 793.63 ms | 8.6% higher |
| `search "Big Buck Bunny Blender"` | 1,071.25 ms | 1,098.37 ms | 2.5% higher |
| Stream: first stdout bytes | 947.00 ms | 976.80 ms | 3.1% higher |
| Stream: first WebM Cluster marker | 989.67 ms | 1,008.23 ms | 1.9% higher |
| Five-second stream throughput from process start | 1.282 MB/s | 1.339 MB/s | 4.4% higher |
| Stream throughput after first Cluster | 1.610 MB/s | 1.674 MB/s | 4.0% higher |
| Full download of 10,206,674 bytes | 3,868.75 ms | 3,593.11 ms | 7.1% lower |
| Full download throughput | 2.638 MB/s | 2.841 MB/s | 7.7% higher |

`info` and `search` returned valid JSON in all runs. The stream's initial response latency was close
between implementations; Rust transferred more data during the five-second window and had lower
CPU use and working memory in this sample.

The five-sample ranges show the remaining network variation:

| Scenario | JavaScript range | Rust range |
| --- | ---: | ---: |
| `--version` response | 72.36–78.10 ms | 38.44–45.02 ms |
| `info` | 694.60–791.00 ms | 785.16–1,041.08 ms |
| `search` | 980.53–1,158.16 ms | 1,028.59–1,182.75 ms |
| Stream first bytes | 816.10–1,030.97 ms | 920.58–1,156.84 ms |
| Stream first Cluster | 847.31–1,061.98 ms | 952.21–1,188.72 ms |
| Full download (three runs) | 3,837.63–3,937.75 ms | 3,413.62–5,375.95 ms |

The full download's Rust range is wide because one of its three runs was a network outlier; the
median is more useful than a single run, but three downloads are still a small sample.

## CPU and working set

| CLI scenario | CPU: JavaScript | CPU: Rust | Peak working set: JavaScript | Peak working set: Rust |
| --- | ---: | ---: | ---: | ---: |
| `--version` | 46.88 ms | 0 ms* | 27.53 MiB | 2.52 MiB |
| `info` | 343.75 ms | 265.62 ms | 78.02 MiB | 19.48 MiB |
| `search` | 203.12 ms | 281.25 ms | 73.33 MiB | 20.93 MiB |
| Five-second stream | 703.12 ms | 656.25 ms | 87.90 MiB | 53.57 MiB |
| Full download | 812.50 ms | 765.62 ms | 113.60 MiB | 53.33 MiB |

*The process CPU clock is quantized; a reported zero means less than one sampling tick, not zero
work. Rust used less peak working set in every measured workload. Search CPU was higher in Rust,
while its search latency was within 2.5% of JavaScript in this run.

The two implementations produced exactly 10,206,674 bytes in every download. All six files had
SHA-256 `f3c47ce00a91c2b4bb558f8b5c5927175ff1f70564a9f58f3f68f2a170d62c4c`. Rust's median working
set was 53.05% lower for this file.

## HTTP gateway

Each gateway was started once; request latencies are medians across three sequential requests.

| Route measurement | JavaScript | Rust |
| --- | ---: | ---: |
| Startup until first healthy `/health` | 527.29 ms | 1,010.08 ms |
| `/health` median | 0.59 ms | 0.18 ms |
| `/info` median | 222.27 ms | 0.55 ms |
| `/stream` response headers median | 338.10 ms | 8.78 ms |
| `/stream` first body read median | 344.40 ms | 131.83 ms |
| Gateway process CPU at end | 453.12 ms | 531.25 ms |
| Gateway peak working set | 81.73 MiB | 53.38 MiB |

The Rust `/info` samples were 336.63, 0.55, and 0.25 ms; the in-process guest-context cache
accounts for the two fast repeats. The JavaScript samples were 659.62, 222.27, and 149.00 ms. Rust
gateway startup was slower in this run, while its warm route handling was faster. `/stream` was
measured after earlier `/info` requests, so the gateway had already resolved that video.

## What changed and why

- **Player metadata cache:** The Rust CLI now keeps the validated player URL and signature
  timestamp in a small six-hour disk cache. A fresh CLI process no longer needs to rediscover the
  `iframe_api` player hash before resolving metadata. QuickJS stays lazy for `info`; stream and
  download work can initialize it while independent visitor data is fetched.
- **Overlapped media setup:** Player preparation and the visitor request run concurrently for cold
  guest playback. This shortens the setup path before the TV player request.
- **Brotli for YouTube JSON:** Node's fetch advertised `br, gzip, deflate`; a diagnostic run showed
  YouTube returned the search response with `Content-Encoding: br` (21,721 compressed bytes). The
  Rust HTTP client previously did not request compressed responses. Enabling reqwest's Brotli
  support lets it receive and decode the same compressed response. This reduced the five-sample
  full-harness Rust search median from 1,407 ms before compression to 1,098 ms after it; the latest
  JavaScript/Rust pair measured 1,071/1,098 ms.

The earlier 2026-12-14 baseline measured Rust `info` at 1,666.55 ms, search at 1,247.27 ms, first
stream bytes at 1,722.34 ms, and the complete download at 4,083.10 ms. The latest same-host medians
are 52.4%, 11.9%, 43.3%, and 12.0% lower, respectively. These cross-day changes are useful evidence
of improvement, but the direct paired comparison above is the better indicator of current parity.

## Conclusion and limits

This run shows Rust starting faster, using substantially less memory, transferring the test file
faster, and reaching near parity on search and first-stream latency. Rust `info` remained 8.6%
slower and first stream output 3.1% slower in the paired medians. The result does not support a
claim that Rust is faster in every operation. It covers one host, one public video, guest itag 251,
normal speed, and no FFmpeg processing; YouTube responses and network latency can change over time.

Run the [benchmark harness](../bench/README.md) to repeat the comparison. It writes raw samples,
output sizes and hashes, comparison deltas, and gateway request arrays to a JSON report.
