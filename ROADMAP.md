# Roadmap

This roadmap describes proposed priorities for ytdlm-rust, an independent open-source Rust toolkit for authorized YouTube audio use. It is based on the current repository and performance report as of 2026-12-17. Priorities are open for discussion; dates, version numbers and delivery are not commitments.

## Current foundation

- [x] Native async Rust engine and CLI in `sdks/rust` and `crates/ytdlm-cli`.
- [x] Streaming, seekable downloads, metadata, search and playback control.
- [x] Optional HTTP gateway; JavaScript implementation and Python/Java integration clients.
- [x] Cross-platform Rust CI workflow configuration.
- [x] Documented paired Rust/JavaScript performance benchmarks.
- [x] Contribution rules, security policy, code of conduct and changelog.

Checked items refer to existing source or documentation, not independently verified release availability or passing CI runs.

## Near term — reliability and contributor experience

- [ ] Verify CI and GitHub release builds on Linux, Windows and macOS; document supported targets and installation steps.
- [ ] Verify release artifacts, publish checksums alongside future binaries, and keep release notes consistent with the changelog.
- [ ] Add regression cases for malformed protocol responses, stream cancellation, seeking, redirects and bounded buffering using sanitized or synthetic fixtures.
- [ ] Expand offline tests and separate network-dependent integration checks so upstream service failures are easier to diagnose.
- [ ] Review credential storage, guest isolation, gateway access control and dependency updates; enable a private vulnerability-reporting channel.
- [ ] Add targeted issue templates and contributor-friendly tasks linked to reproducible problems.

## Next — SDK and gateway quality

- [ ] Review public Rust APIs and error types, and expand runnable examples for streaming, downloads and progress handling.
- [ ] Document and test HTTP gateway response contracts, timeouts, cancellation and API-key handling.
- [ ] Expand Python and Java integration tests; document compatibility expectations and evaluate package distribution without assuming registry names are available.
- [ ] Review Rust and JavaScript feature coverage using [docs/RUST_PARITY.md](docs/RUST_PARITY.md).
- [ ] Keep existing JavaScript runtime dependency-free and document expected compatibility differences.

## Ongoing — performance and maintenance

- [ ] Repeat paired CLI and gateway benchmarks across supported platforms; record environment, sample counts and raw results.
- [ ] Track startup, first-byte latency, throughput, memory use and output integrity together instead of optimizing a single metric.
- [ ] Monitor upstream protocol changes and keep HTTP transport fallback paths reliable.
- [ ] Improve documentation, accessibility of examples, dependency review and reproducibility of bug reports.

See [docs/PERFORMANCE.md](docs/PERFORMANCE.md) and [bench/README.md](bench/README.md) for the existing benchmark baseline.

## Project boundaries

The project works with unencrypted media streams and does not pursue DRM circumvention or unauthorized access. Examples and test media must be authorized for use. Account tokens and personal data must never be published. See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## Get involved

Suggest a priority or report a reproducible problem in the [GitHub issue tracker](https://github.com/DarkCreative1/ytdlm-rust/issues). For implementation contributions, read [CONTRIBUTING.md](CONTRIBUTING.md) first. Roadmap items may be refined or reprioritized based on feedback and maintainer capacity.
