# Security Policy

## Scope and supported versions

This policy covers the `DarkCreative1/ytdlm-rust` repository: the native Rust library (`sdks/rust`), CLI (`crates/ytdlm-cli`), optional HTTP gateway, JavaScript implementation and bundled SDKs.

Security triage prioritizes the latest published version of each maintained component and reproducible issues on the current default branch.

| Component | Version declared in the repository | Triage priority |
| --- | --- | --- |
| Rust workspace (`ytdlm-rs`, `ytdlm-cli`) | 2.0.0 | Current development line |
| Node.js package (`@ytdlm/ytdlm`) | 1.1.1 | Current checked-in version |
| Older versions | — | Best effort; no guaranteed backports |

These are source manifest versions, not a statement that binaries or packages have been released. See [GitHub Releases](https://github.com/DarkCreative1/ytdlm-rust/releases) for published artifacts. No fixed support window or response-time SLA is promised.

## Reporting a vulnerability

1. Prefer [GitHub private vulnerability reporting](https://github.com/DarkCreative1/ytdlm-rust/security/advisories/new) if it is enabled for this repository.
2. If private reporting is unavailable, look for a contact channel on the [maintainer's GitHub profile](https://github.com/DarkCreative1). If necessary, open a [GitHub issue](https://github.com/DarkCreative1/ytdlm-rust/issues/new) requesting a private reporting channel **without** describing the vulnerability publicly.
3. Share the component and version or commit, operating system and relevant configuration, affected behavior, likely impact, and a minimal, sanitized reproduction through the private channel.
4. Coordinate disclosure with the maintainer where practical. Do not publish active credentials, personal data or sensitive exploit details in public issues, pull requests or logs.

Reports will be reviewed as maintainer availability permits. Acknowledgment, investigation, remediation and disclosure timing depend on the report and available resources.

## Security-sensitive areas

- Account authorization and local credential storage, including `auth.json`, OAuth tokens and cookies.
- Anonymous guest-session isolation and accidental disclosure of account data.
- HTTP gateway API-key validation, access control, network exposure and resource exhaustion.
- Parsing untrusted streaming responses, WebM/EBML data, redirect handling, and temporary files.
- Dependency and release-artifact integrity.

Please test only systems and accounts you own or are authorized to assess. Do not access other users' data or disrupt services.

## Safe deployment

- Bind the gateway to loopback (`127.0.0.1`) for local use. Set a strong `YTDLM_API_KEY` before permitting remote access; use HTTPS and appropriate network access restrictions for remote deployments.
- Never commit authorization files, cookies, access tokens or API keys. Redact secrets from debug output, test fixtures and reports. Revoke or rotate exposed credentials.
- Keep Rust, Node.js and optional FFmpeg dependencies up to date. Prefer verifiable project release artifacts or builds from reviewed source.
- Use only media you are authorized to access. The project is limited to unencrypted streams and does not accept contributions intended to circumvent DRM.

For ordinary bugs, use the [issue tracker](https://github.com/DarkCreative1/ytdlm-rust/issues). For contribution requirements, see [CONTRIBUTING.md](CONTRIBUTING.md).
