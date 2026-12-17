<div align="center">

<img src="docs/assets/ytdlm-hero.png" alt="Studio headphones and an audio waveform on a laptop" width="100%">

# ytdlm-rust

**A native Rust toolkit for streaming and downloading YouTube audio.**

Stream live WebM/Opus audio, save seekable files, look up video details, or search—all from one async Rust library and CLI.

<p>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-blue.svg" alt="GPL-3.0 license"></a>
  <img src="https://img.shields.io/badge/Rust-1.89%2B-orange.svg" alt="Rust 1.89 or newer">
  <img src="https://img.shields.io/badge/edition-2024-informational.svg" alt="Rust 2024 edition">
</p>

[![Rust CI](https://github.com/DarkCreative1/ytdlm-rust/actions/workflows/rust-build.yml/badge.svg)](https://github.com/DarkCreative1/ytdlm-rust/actions/workflows/rust-build.yml)
![GitHub Stars](https://img.shields.io/github/stars/DarkCreative1/ytdlm-rust)
![GitHub Forks](https://img.shields.io/github/forks/DarkCreative1/ytdlm-rust)
![GitHub Issues](https://img.shields.io/github/issues/DarkCreative1/ytdlm-rust)
![GitHub Downloads](https://img.shields.io/github/downloads/DarkCreative1/ytdlm-rust/total)
![Last Commit](https://img.shields.io/github/last-commit/DarkCreative1/ytdlm-rust)
![GitHub Release](https://img.shields.io/github/v/release/DarkCreative1/ytdlm-rust)

[Get started](#-get-started) · [CLI guide](#-command-line) · [Rust library](#-use-the-rust-library) · [HTTP gateway](#-http-gateway)

</div>

> **Project notice:** This is an independent project and is not affiliated with YouTube or Google. It handles unencrypted media streams. You are responsible for having permission to access and use any content and for following applicable service terms. See [DISCLAIMER.md](DISCLAIMER.md).

## What you can do

- **Stream audio** as it arrives, or download a seekable WebM/Opus file.
- **Find videos** with search and retrieve track metadata from a URL or video ID.
- **Control playback** with seeking, looping, and speed adjustment.
- **Choose a format** explicitly or let `bestaudio` select one. Guest formats are available without sign-in; Premium format 774 requires saved TV authorization.
- **Build integrations** with the async Rust library, optional HTTP gateway, or the JavaScript and Python clients.

<div align="center">
  <img src="docs/assets/streaming-studio.png" alt="Headphones beside a live audio waveform" width="31%">
  <img src="docs/assets/developer-workspace.png" alt="Developer workspace with the Rust audio toolkit" width="31%">
  <img src="docs/assets/playback-controls.png" alt="Audio playback controls and seek position" width="31%">
</div>

<p align="center"><sub>Find a video · Choose an interface · Control playback</sub></p>

## 📊 Performance snapshot

In a paired CLI benchmark on Windows x64, the Rust version had lower median latency across all six measured tasks. Bars compare median time with the JavaScript result as the baseline; each row also shows the median and slowest sample. Search CPU, peak memory, and stream throughput are included separately.

<p align="center">
  <img src="docs/assets/benchmark-results.svg" alt="Paired CLI benchmark chart: Rust median latency is 33 to 55 percent of JavaScript across six tasks, with 1.88 times the streaming throughput." width="100%">
</p>

<p align="center"><sub>12 paired fresh-process samples for startup, info, search, and streaming · 4 complete downloads per implementation · Guest format 251 · Windows x64 · <a href="docs/PERFORMANCE.md">Full benchmark report and methodology</a></sub></p>

## 🚀 Get started

### Requirements

- Rust and Cargo **1.89 or newer**.
- FFmpeg is optional. Install it only if you plan to use a speed mode that requires transcoding.

### Install the CLI

From a clone of this repository, run:

```sh
cargo install --path crates/ytdlm-cli
ytdlm --help
```

Or run commands directly without installing:

```sh
cargo run -p ytdlm-cli -- --help
```

## 🎧 Command line

The CLI accepts a YouTube URL or video ID. Here are common tasks:

| Task | Command |
| --- | --- |
| Download a seekable audio file | `ytdlm download "https://www.youtube.com/watch?v=aqz-KE-bpKQ" -o ./downloads/` |
| Stream audio to stdout | `ytdlm stream aqz-KE-bpKQ -o -` |
| Show video details | `ytdlm info aqz-KE-bpKQ --json` |
| Search for videos | `ytdlm search "lofi hip hop" --limit 5` |
| Change playback speed | `ytdlm stream aqz-KE-bpKQ --speed 1.25` |
| Start the local HTTP gateway | `ytdlm serve --host 127.0.0.1 --port 8787` |

For a one-off run from the source tree, replace `ytdlm` with `cargo run -p ytdlm-cli --`, for example:

```sh
cargo run -p ytdlm-cli -- search "lofi hip hop" --limit 5
```

Use `ytdlm <command> --help` to see all options. The default format is `bestaudio`; use `--format 249`, `250`, `251`, or `774` to choose one directly. Premium format 774 needs TV authorization. Run `ytdlm auth login` to connect a device, `ytdlm auth status` to check authorization, or `ytdlm auth logout` to remove it. Use `--guest` to force anonymous playback.

## 🦀 Use the Rust library

Add the library to your application's `Cargo.toml`:

```toml
[dependencies]
ytdlm-rs = { git = "https://github.com/DarkCreative1/ytdlm-rust" }
futures-util = "0.3"
tokio = { version = "1", features = ["full"] }
```

Stream audio chunks and write them to stdout:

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

The library also supports file downloads, progress callbacks, continuous streams, playback controls, and metadata. See the [Rust and JavaScript feature guide](docs/RUST_PARITY.md) and the [`sdks/rust`](sdks/rust) crate.

## 🌐 HTTP gateway

Start the gateway from the CLI:

```sh
ytdlm serve --host 127.0.0.1 --port 8787
```

Available endpoints:

| Endpoint | Purpose |
| --- | --- |
| `GET /health` | Check that the gateway is running |
| `GET /search?q=<query>` | Search for videos |
| `GET /info?id=<video-id>` | Retrieve video metadata |
| `GET /stream?id=<video-id>` | Stream audio |

Set `YTDLM_API_KEY` to require an API key. Send the key in an `X-API-Key` header or as a bearer token. Configure the bind address with `YTDLM_HOST` and `YTDLM_PORT`.

## 📦 Other clients

- **JavaScript / Node.js:** The package includes a CLI and CommonJS/ES module APIs. Install with `npm install @ytdlm/ytdlm` (Node.js 18+). The JavaScript implementation lives in [`src`](src).
- **Python:** See the [Python SDK guide](sdks/python/README.md). It connects through the CLI or HTTP gateway.
- **Java:** See the [Java client](sdks/java/YtdlmClient.java) and [Maven configuration](sdks/java/pom.xml). It connects through the HTTP gateway.

## 🗂️ Project structure

```text
crates/ytdlm-cli/   Rust command-line app
sdks/rust/          Async Rust library
sdks/javascript/    JavaScript integration examples
sdks/python/        Python client and guide
sdks/java/          Java HTTP client
src/                JavaScript package
docs/               Guides and performance notes
test/               JavaScript checks
```

## 🛠️ Development

```sh
cargo fmt --all -- --check
cargo check --workspace --all-features
cargo test --workspace --all-features
npm test
```

Some JavaScript checks use the network and depend on the external service being available. Contributions are welcome; please read [CONTRIBUTING.md](CONTRIBUTING.md) first.

## 📄 License

This repository is distributed under the [GNU General Public License v3.0 only (GPL-3.0-only)](LICENSE). The original MIT copyright and license notice for inherited code from [yt-dlm/ytdlm](https://github.com/yt-dlm/ytdlm) is preserved in [LICENSE-MIT](LICENSE-MIT). See [DISCLAIMER.md](DISCLAIMER.md) for the project usage notice.

