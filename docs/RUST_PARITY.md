# Rust and JavaScript feature comparison

This comparison is based on the checked-in JavaScript package (`1.1.1`) and Rust workspace (`2.x`).
Both implementations cover the core playback, download, search, metadata, authorization, and HTTP
gateway features. The Rust API is a native implementation, not a drop-in replacement for Node.js
types or JavaScript call signatures.

## Engine and library

| Capability | JavaScript package | Rust implementation |
| --- | --- | --- |
| YouTube IDs, URLs, and search queries | `extractVideoId`, `searchVideos`, `getInfo` | `extract_video_id`, `search_videos`, `YtdlmClient::get_info` |
| Guest audio formats and Premium 774 | Supported, with OAuth device authorization; automatically chooses 774 when authorized and no format is forced | `AudioFormat` and `InnertubeClient`, with OAuth device authorization and per-call tokens; `BestAudio` automatically chooses 774 when authorized and otherwise falls back to guest audio |
| Rotating guest visitors | TTL-bounded pool | TTL-bounded pool with background replenishment and a hard pool limit |
| Player decipher and SABR/UMP playback | Player discovery with forced refresh, decipher, UMP parsing, playback-cookie handling, and missing-range recovery | iframe player discovery with explicit refresh, signature timestamp extraction, bounded QuickJS sandbox, UMP parsing, playback-cookie handling, and missing-range recovery |
| Protobuf and WebM utilities | Public protobuf/UMP and EBML/WebM helpers | `protocol` and `webm` modules expose byte concatenation, varint, Base64, protobuf, UMP, EBML, and WebM helpers, stateful cluster retention/metrics, missing-range lookup, and in-memory or spooled seekable-file builders |
| WebM/Opus stream and seekable download | Bounded live streams; file download assembles a complete result buffer | Bounded live streams; file download spools media bytes to disk; optional in-memory `DownloadBuffer` |
| Speed and pitch | Container adjustment or optional FFmpeg | Container adjustment or optional FFmpeg, including per-call executable selection |
| Progress and looping | Stream/download callbacks and stream events | Stream/download callbacks, continuous-track progress, watchable loop state, and per-loop notifications |
| Continuous tracks/providers | Arrays or a provider function; playlist loops by default | `TrackProvider`; `stream_continuous_tracks` loops by default and `_with_loop` makes the choice explicit |
| Multi-guild music state | Consuming bot supplies queue and player controls; an example integration is included | `GuildMusicManager` handles queues, loop modes, seek, speed, radio providers, skip, and guild cleanup |

`GuildMusicManager` is an addition to the Rust workspace and is voice-backend-neutral. An adapter calls `advance`, creates an audio stream from
the returned `PlaybackRequest`, calls `mark_started` when playback begins, and applies later seek/speed
requests to its player. The core crate does not pull in Serenity, Songbird, or Twilight.

## Public API mapping

The table maps the checked-in JavaScript package exports to their Rust entry points. Rust uses
snake_case names and typed `Result`/stream APIs, so this is capability mapping rather than source
compatibility.

| JavaScript export | Rust entry point |
| --- | --- |
| `new Ytdlm(options)` and its `stream`, `streamContinuous`, `download`, `getInfo`, `search`, and `serve` methods | `YtdlmClient::from_config` with `ClientConfig`; `stream_audio`, `stream_continuous`, `download_audio`, `get_info`, `search_videos`, and `start_server` (optional `server` feature) |
| `streamAudio`, `createSabrAudioStream` | `YtdlmClient::stream_audio` and `stream_audio_with_progress`; `AudioStream` exposes metadata, progress, and loop notifications |
| `streamContinuous`, `createContinuousAudioStream` | `stream_continuous`, `stream_continuous_tracks`, `stream_continuous_tracks_with_loop`, and the `TrackProvider` trait |
| `downloadAudio`, `downloadSabrAudio` | `download_audio`, `download_audio_default`, `download_audio_to_buffer`, and progress variants |
| `getInfo`, `resolveSabrContext` | `get_info`, `get_info_with_options`, and `InnertubeClient::resolve_context` |
| `searchVideos` | `YtdlmClient::search_videos` / `InnertubeClient::search_videos` |
| `extractVideoId`, `sanitizeFilename` | `extract_video_id`, `sanitize_filename` |
| `getGuestVisitorData` | `InnertubeClient::get_guest_visitor_data` |
| Speed constants, `normalizePlaybackSpeed`, `buildAtempoFilter` | `MIN_PLAYBACK_SPEED`, `MAX_PLAYBACK_SPEED`, `normalize_speed`, `build_atempo_filter` |
| `auth.loadStoredAuth`, `clearStoredAuth`, `requestTvDeviceCode`, `pollTvDeviceToken`, `getValidTvAccessToken` | `AuthStore::load` / `clear`; `InnertubeClient::request_device_code`, `poll_device_token`, and `get_valid_tv_access_token` |
| `webm` helpers and `WebmClusterAssembler` | Public `webm` module: EBML readers/encoders, init parsing/patching, seek head/cues, seekable builders, cluster metrics, and `WebmClusterAssembler` |
| `protobuf` helpers and `demuxUmp` | Public `protocol` module: varints, chunk concatenation, Base64, protobuf fields/messages, ABR builders, UMP demux, and `UMP_AUDIO_ITAGS` |
| `decipher.getPlayerContext`, `decipherSabrUrl` | `PlayerDecipher::player_context`, `refresh_player_context`, `decipher_sabr_url`, and `decipher_sabr_url_auto` |
| `transcode.resolveFfmpegBinary`, `createFfmpegSpeedStream`, `transcodeWebmBuffer` | `resolve_ffmpeg`, `transcode_stream`, `transcode_buffer`, and `transcode_file` |
| `startServer` | `start_server` and `server_router` behind the Rust crate's optional `server` feature |

The remaining public-surface differences are language-level: Rust callers use `StreamOptions`, async
streams, and explicit download result types. JavaScript `Readable` event names and flexible
`downloadAudio(target, outputPath, options)` calls are not accepted as Rust source code; equivalent
stream, progress, loop, buffer, and file-download capabilities are provided through the Rust APIs.

## CLI and gateway

The Rust CLI supports explicit `stream`, `download`, `info`, `search`, `serve`, and `auth` commands.
Without a command, a target downloads by default, `-o -` streams, and `-j` resolves JSON info. The
default format is automatic, matching the JavaScript package's authorized Premium fallback.
Compatibility aliases are accepted, including `--rate`, `--start-ms`, `--infinite`,
`--max-downloads`, `--no-warnings`, `--no-playlist`, `--extract-audio`, and `-x`.

The Rust CLI also exposes `--speed-mode`, `--ffmpeg-path`, and `--strict-hq`; these options are
available through the JavaScript library, but not its CLI. Both CLIs print JSON for `info` and
support `download -o -`; Rust assembles the seekable file on disk before streaming it to stdout.

The optional HTTP gateway keeps the `/`, `/health`, `/search`, `/info`, and `/stream` routes, accepts
legacy query aliases, reads `YTDLM_HOST`, `YTDLM_PORT`, and `YTDLM_API_KEY`, and returns JSON errors
for unknown routes. The `host` setting accepts IP addresses and DNS names, matching the JavaScript
server. Both gateways play comma-separated track lists once by default; library continuous-stream
helpers loop by default. `YtdlmClient::get_stream_url_with_options` builds URLs with format, speed,
start offset, loop, pitch, and speed-mode options.

## Compatibility notes

- Authentication is stored at `$YTDLM_CONFIG_DIR/auth.json` or `~/.ytdlm/auth.json`; OAuth client
  values can be overridden with `YTDLM_OAUTH_CLIENT_ID` and `YTDLM_OAUTH_CLIENT_SECRET`.
- `FFMPEG_PATH` and the legacy `YTDLM_FFMPEG` environment variable can select FFmpeg. Per-call
  Rust options and the CLI `--ffmpeg-path` take precedence.
- Default format selection uses authorized 774 when available; otherwise it falls back to guest
  audio. Explicit guest formats always bypass the TV authorization token.
- `ClientConfig.default_itag` uses `0` for automatic selection; a supported itag becomes the
  format for `AudioFormat::ClientDefault` and the compatibility URL/subprocess helpers.
- Normal streaming and file downloads remain bounded. `DownloadBuffer` intentionally retains the
  complete output in memory because callers explicitly request that result type.
- The JavaScript file-download path retains clusters and assembles the result in memory. Rust writes
  media bytes to a temporary spool file and retains cluster range metadata while constructing the
  output. In the measured 10.2 MB download, Rust's peak working set was 57.86 MiB versus 112.93 MiB
  for JavaScript, while median wall time was 4,083 ms versus 3,716 ms. This single-track result shows
  the memory tradeoff and does not establish performance for longer files. See
  [the full benchmark report](PERFORMANCE.md).
- The public library surfaces differ. JavaScript `Readable` streams, event emitters, and individual
  utility exports do not have source-compatible Rust counterparts; Rust exposes async streams,
  typed options, and Rust-specific modules instead.
- The Rust media and network pipeline does not launch Node.js. It embeds QuickJS to execute the
  decipher function extracted from YouTube's changing player script. FFmpeg remains optional and
  is launched only for audio processing modes that need it.
- Rust installs rustls's `ring` crypto provider as the process-wide default before building its
  HTTPS clients. This avoids the roughly 250–300 ms first-handshake overhead of `aws-lc-rs` in
  fresh CLI and gateway processes; certificate verification still uses the platform verifier.
- Search uses the TVHTML5 Innertube client with the video filter (`params=EgIQAQ%3D%3D`), which
  returns a much smaller response than the unfiltered JavaScript WEB request. Rust parses TVHTML5
  `lockupViewModel` entries and keeps the legacy `videoRenderer` walker as a fallback. Search
  requests use HTTP/3 (QUIC) by default, with automatic fallback to the pooled HTTP/2 client when
  UDP is blocked or a request fails; `YTDLM_DISABLE_HTTP3=1` forces HTTP/2. The TV player request
  stays on HTTP/2 because fetching it over HTTP/3 makes YouTube return a slower googlevideo SABR
  edge.
- Rust callers configure `StreamOptions` per call; its `ClientDefault` format inherits the client
  configuration, while explicit `BestAudio` requests automatic format selection. `speed: None`
  inherits the configured speed, while `Some(1.0)` explicitly requests normal speed. `ClientConfig`
  seeds the default itag, speed, and guest mode, and `YtdlmClient::default_stream_options` returns
  those defaults.
- Live service availability, account authorization, and installed FFmpeg are external conditions
  that can affect runtime behavior.

## Development checks

Run the Rust formatting, build, and test checks from the repository root:

```powershell
cargo fmt --all -- --check
cargo check --workspace --all-features
cargo test --workspace --all-features
```
