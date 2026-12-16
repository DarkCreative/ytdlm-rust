# ytdlm

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![Node.js 18+](https://img.shields.io/badge/Node.js-18%2B-brightgreen.svg)](package.json)
[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](Cargo.toml)

`ytdlm` is a SABR/UMP WebM/Opus streaming and download project. It includes a native Rust library and CLI, an optional HTTP gateway, and existing JavaScript, Python, and Java integrations.

The Rust workspace is the recommended path for new Rust applications. The JavaScript package remains available on npm. The implementation handles unencrypted media streams; users are responsible for having permission to access and use the content and for following applicable service terms. This project is independent and is not affiliated with YouTube or Google.

The playback, networking, protocol, and file assembly paths run in the Rust application without
launching Node.js. YouTube rotates JavaScript player code, so the Rust crate embeds QuickJS to run
the small decipher function it extracts. FFmpeg is an optional external program for audio speed
processing; it is not needed for ordinary playback or downloads.

## Contents

- [Features](#features)
- [JavaScript and Rust comparison](#javascript-and-rust-comparison)
- [Performance](#performance)
- [Requirements](#requirements)
- [Rust CLI](#rust-cli)
- [Rust library](#rust-library)
- [HTTP gateway](#http-gateway)
- [Other SDKs](#other-sdks)
- [Development](#development)
- [Project layout](#project-layout)
- [Contributing and license](#contributing-and-license)

## Features

- Stream WebM/Opus audio and download seekable WebM/Opus files.
- Resolve track information and search for videos.
- Adjust playback speed, seek, and loop streams.
- Use optional FFmpeg processing or container speed adjustment.
- Run an optional Axum HTTP gateway with an API-key option.
- Use the Rust library directly or integrate through the JavaScript, Python, and Java clients.

See the [Rust and JavaScript feature comparison](https://github.com/yt-dlm/ytdlm/blob/main/docs/RUST_PARITY.md) for API and CLI details.

## JavaScript and Rust comparison

The Rust workspace is a native implementation of the existing JavaScript `ytdlm` package. The
main playback capabilities are present in both, but the APIs and a few CLI behaviors are not
drop-in compatible.

| Capability | JavaScript package (`1.1.1`) | Rust workspace (`2.x`) | Difference |
| --- | --- | --- | --- |
| SABR/UMP WebM/Opus stream and seekable file download | Yes | Yes | Both support guest formats 249/250/251 and authorized Premium format 774, and automatically select Premium when authorization is available unless a guest format is forced. |
| Track info and video search | Yes | Yes | Both expose these through their library, CLI, and HTTP gateway. |
| Seek, speed, pitch, and looping | Yes | Yes | Rust CLI adds `--speed-mode`, `--ffmpeg-path`, and `--strict-hq`; the JS library has corresponding processing options, but its CLI does not expose them. |
| Continuous tracks and provider-based playback | Yes | Yes | Both libraries support continuous playback; both gateways accept comma-separated track IDs and play them once by default. |
| OAuth device login and saved TV authorization | Yes | Yes | Both support login, status, and logout. |
| HTTP gateway and API-key protection | Yes | Yes | Both provide health, search, info, and stream routes. |
| Guild queue and playback-state manager | Example integration | `GuildMusicManager` | Rust includes a voice-library-neutral queue/loop/seek/speed manager; the JS package leaves this to the consuming bot. |

The Rust library is **not a source-compatible replacement** for the JavaScript API: Node streams,
event emitters, and individual JS helper exports have Rust equivalents with different types and
calling conventions. Rust now matches the JavaScript CLI's JSON `info` output and supports
`download -o -`; it assembles the seekable file on disk before streaming it to stdout. Use the Rust
library's `download_audio_to_buffer` when the caller needs a complete in-memory result.

More detail is in the [Rust and JavaScript feature comparison](https://github.com/yt-dlm/ytdlm/blob/main/docs/RUST_PARITY.md).

## Performance

The latest complete paired CLI benchmark used Windows x64, guest itag 251, and normal playback speed. Each implementation had one warm-up and 12 fresh-process paired samples. Rust used an isolated temporary cache shared across its benchmark subprocesses. The build used portable Zig; C++ Build Tools were not installed. Follow-up measurements, the TLS provider diagnosis, and the current pipeline tuning are documented in the [detailed performance report](docs/PERFORMANCE.md).

| CLI workload (median) | JavaScript | Rust | Rust vs. JavaScript |
| --- | ---: | ---: | ---: |
| Process startup | 81 ms | 27 ms | 67.0% lower |
| Info | 714 ms | 307 ms | 57.1% lower |
| Search | 939 ms | 500 ms | 46.8% lower |
| Stream first byte | 835 ms | 462 ms | 44.6% lower |
| Complete stream to the 5 s window | 3.18 s | 1.71 s | 46.4% lower |
| Stream rate after first WebM Cluster | 4.34 MB/s | 8.17 MB/s | 88.3% higher |
| Complete 10.2 MB download | 3.37 s | 1.74 s | 48.2% lower |

All eight downloads had the same 10,206,674-byte size and SHA-256, and Rust used less median CPU
and 41–95% less peak working set in every workload. Rust installs rustls's `ring` crypto provider
at startup, avoiding the roughly 250–300 ms first-handshake overhead of `aws-lc-rs` in fresh
processes. Search now uses the TVHTML5 Innertube client with the video filter (`EgIQAQ==`), which
returns a ~57 KB response instead of a ~516 KB unfiltered one, and sends search requests over
HTTP/3 (QUIC) with automatic fallback to the pooled HTTP/2 client; `YTDLM_DISABLE_HTTP3=1`
forces the HTTP/2 path. The TV player request stays on HTTP/2 because fetching it over HTTP/3 made
YouTube return a slower googlevideo edge for the SABR stream. Dedicated paired search runs
measured 49.6–52.7% lower medians, and the first search through a fresh gateway took 380–480 ms
versus 610–710 ms for JavaScript (32–46% lower, bounded by YouTube's search response time);
repeated identical gateway searches are served from a short-lived in-process cache (0.18 ms median
versus ~650 ms). The first gateway `/info` took 142.40 ms in Rust versus 661.10 ms in JavaScript.
The report includes raw samples, gateway measurements, and earlier follow-ups.

## Requirements

- Rust and Cargo **1.89 or newer** for the Rust workspace.
- Node.js **18 or newer** for the npm package and JavaScript CLI.
- FFmpeg is optional. It is needed only when a selected speed mode requires transcoding.

## Rust CLI

Install the CLI from a checkout:

```sh
cargo install --path crates/ytdlm-cli
```

Or run it without installing:

```sh
cargo run -p ytdlm-cli -- --help
cargo run -p ytdlm-cli -- info aqz-KE-bpKQ --json
cargo run -p ytdlm-cli -- search "Big Buck Bunny" --limit 5 --json
cargo run -p ytdlm-cli -- stream aqz-KE-bpKQ --output -
cargo run -p ytdlm-cli -- download aqz-KE-bpKQ --output ./downloads/
```

The CLI also has `serve` and `auth` commands. Use `ytdlm <command> --help` for command options. Stream data is written to stdout when `--output -` is selected; status messages are written to stderr.

The Rust CLI caches YouTube player metadata and anonymous visitor data in the platform cache directory. Set `YTDLM_CACHE_DIR` to choose another cache location; a `ClientConfig.cache_dir` value takes precedence for Rust library users. Search requests use HTTP/3 by default and fall back to HTTP/2 automatically when UDP is unavailable; set `YTDLM_DISABLE_HTTP3=1` to force HTTP/2. The TV player request stays on HTTP/2 because YouTube returns a slower googlevideo SABR edge when it is fetched over HTTP/3.

Playback options include `--format 249|250|251|774|bestaudio`, `--start <milliseconds>`, `--speed <0.10..4.00>`, `--speed-mode auto|ffmpeg|container`, `--tape`, and `--loop`. Without a saved TV authorization, automatic format selection uses guest audio. Use `--guest` or an explicit guest format to force anonymous playback.

## Rust library

The library crate is in [`sdks/rust`](https://github.com/yt-dlm/ytdlm/tree/main/sdks/rust). This example streams audio to stdout:

```rust
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;
use ytdlm_rs::{ClientConfig, StreamOptions, YtdlmClient};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = YtdlmClient::from_config(ClientConfig::default())?;
    let mut audio = client
        .stream_audio("aqz-KE-bpKQ", StreamOptions::default())
        .await?;

    while let Some(chunk) = audio.next().await {
        tokio::io::stdout().write_all(&chunk?).await?;
    }

    Ok(())
}
```

`AudioStream` exposes resolved track metadata and progress and loop notifications. The library also provides file downloads, continuous streams, playback controls, and a voice-backend-neutral `GuildMusicManager`. The [feature comparison](https://github.com/yt-dlm/ytdlm/blob/main/docs/RUST_PARITY.md) describes these APIs.

## HTTP gateway

The Rust CLI starts the optional gateway:

```sh
cargo run -p ytdlm-cli -- serve --host 127.0.0.1 --port 8787
```

The gateway provides `/health`, `/search`, `/info`, and `/stream` routes. Set `YTDLM_API_KEY` to require an API key on requests; send it in an `X-API-Key` header or as a bearer token. `YTDLM_HOST` and `YTDLM_PORT` configure the server defaults; command-line options can also set the host and port. The JavaScript CLI includes a compatible gateway through `ytdlm serve`.

## Other SDKs

- **JavaScript / Node.js:** Install `@ytdlm/ytdlm` from npm. It includes a CLI and CommonJS/ES module APIs.

  ```sh
  npm install --global @ytdlm/ytdlm
  ```

- **Python:** See the [Python SDK guide](https://github.com/yt-dlm/ytdlm/blob/main/sdks/python/README.md). The client uses the `ytdlm` CLI or HTTP gateway.
- **Java:** See the [Java client](https://github.com/yt-dlm/ytdlm/blob/main/sdks/java/YtdlmClient.java) and [Maven configuration](https://github.com/yt-dlm/ytdlm/blob/main/sdks/java/pom.xml). The client uses the HTTP gateway.

The [JavaScript Discord example](https://github.com/yt-dlm/ytdlm/blob/main/sdks/javascript/discord-js-bot.js) shows one way to connect the stream to a voice application.

## Development

Format and check the Rust workspace with:

```sh
cargo fmt --all -- --check
cargo check --workspace --all-features
cargo test --workspace --all-features
```

The JavaScript suite is run with `npm test`. It includes live network checks, so those checks need access to the external service and can depend on its availability.

## Project layout

```text
.
├── .github/              CI and dependency update workflows
├── crates/ytdlm-cli/    Rust command-line application
├── docs/                Rust and JavaScript feature comparison
├── sdks/java/           Java HTTP client
├── sdks/python/         Python client and guide
├── sdks/rust/           Rust library
├── sdks/javascript/     JavaScript Discord example
├── src/                 JavaScript package implementation
├── test/                JavaScript verification suite
├── Cargo.toml           Rust workspace manifest
├── Cargo.lock           Locked Rust dependency versions
└── package.json         npm package manifest
```

## Contributing and license

Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request. The project is licensed under the [GNU General Public License v3.0](LICENSE). The original MIT license notice is preserved in [LICENSE-MIT](LICENSE-MIT). See [DISCLAIMER.md](DISCLAIMER.md) for the project’s usage and legal notice.
