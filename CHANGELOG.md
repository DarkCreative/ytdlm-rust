# Changelog

Notable changes to ytdlm-rust will be recorded here. Entries distinguish repository changes from published releases. The Rust workspace and the original Node.js package use separate version numbers.

## [Unreleased]

## Rust 2.1.0 (2027-01-02)

### Security

- The HTTP gateway sends `Access-Control-Allow-Origin: *` only when an API key is configured. Set `YTDLM_CORS_ORIGIN` to allow a specific browser origin without a key.
- The Rust gateway limits shared spools to 512 MiB each and 32 at a time.
- The Node gateway compares API keys in constant time and no longer exits when a stream fails to start.
- OAuth tokens are written with owner-only permissions; the player cache moved out of the shared temp directory.

### Documentation

- Add a security reporting policy, community code of conduct, changelog and development roadmap.
- Add CI and repository status badges to the README (2026-12-17).

## Rust 2.0.0 — repository baseline (2026-12-16)

This section summarizes the initial Rust workspace and subsequent changes recorded in the repository on 2026-12-16 (UTC). Version 2.0.0 is declared in [Cargo.toml](Cargo.toml); this date is a source-history milestone, not a verified release date.

### Added

- Native asynchronous Rust engine (`ytdlm-rs`) and CLI (`ytdlm-cli`), using Rust 2024 edition and minimum Rust 1.89.
- Audio streaming and seekable WebM/Opus downloads, video metadata and search, playback controls and guest/authenticated operation.
- Optional HTTP gateway with health, info, search and streaming endpoints and configurable API-key protection.
- Rust workspace and language SDK documentation, including Python and Java gateway clients.
- Multi-platform Rust CI configured for Linux, Windows and macOS.
- GitHub-only platform binary release workflow configuration.

### Performance

- Select a faster TLS crypto provider and optimize fresh-process search.
- Use video-filtered search and HTTP/3 with fallback to HTTP/2; keep the player request on HTTP/2.
- Warm gateway connections and document paired CLI and gateway benchmarks.
- In the documented Windows x64 comparison, Rust showed lower median latency for the six measured CLI workloads. Complete-download results matched by size and SHA-256 in the recorded sample. These findings are environment-specific; see [performance methodology and results](docs/PERFORMANCE.md).

### Fixed

- Avoid changing shared authentication parent directory permissions.
- Correct release workflow expressions and source checkout for manual builds.
- Support building source archives for SHA-256 Git repositories.

## JavaScript 1.1.1 — inherited component baseline

The checked-in [package.json](package.json) declares `@ytdlm/ytdlm` version 1.1.1, Node.js 18+ support, and [yt-dlm/ytdlm](https://github.com/yt-dlm/ytdlm) as its upstream repository. The existing JavaScript CLI, CommonJS/ES module APIs and gateway remain in this source tree. This is a component baseline, not a reconstructed upstream release history or a claim of a new npm publication.

## History and releases

- [GitHub commit history](https://github.com/DarkCreative/ytdlm-rust/commits/main/)
- [Published releases](https://github.com/DarkCreative/ytdlm-rust/releases)
- [Rust / JavaScript feature parity](docs/RUST_PARITY.md)

For future entries, record meaningful additions, changes, fixes, removals and security updates under Unreleased. Move relevant entries to a dated release section when a release is actually published. Preserve upstream attribution and document breaking changes explicitly.
