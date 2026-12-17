# Contributing to ytdlm

Thank you for considering contributing to **`ytdlm`**. Contributions to protocol handling, WebM assembly, the Rust workspace, and the language SDKs are welcome.

To keep the repository maintainable and safe to use, please follow the guidelines below.

---

## 1. Content and Account Data

Please follow these rules in code, tests, examples, issues, and pull requests:

1. **NO Copyrighted Commercial Media in Tests, Docs, or PRs**:
   - Do not add copyrighted commercial media to tests or examples. Use public-domain or openly licensed media, or content you have permission to use.
2. **NO DRM Circumvention**:
   - `ytdlm` only interacts with unencrypted media streams. Pull requests that attempt to bypass, decrypt, or circumvent Digital Rights Management (DRM) systems (such as Widevine, PlayReady, or FairPlay) will be rejected immediately.
3. **NO Hardcoded Credentials, Cookies, or Tokens**:
   - Never commit personal `auth.json` files, OAuth tokens, cookies, or private API keys.

---

## 2. Technical & Architecture Guidelines

1. **Keep the JavaScript Distribution Dependency-Free**:
   - The existing JavaScript engine (`src/*.js` and `bin/ytdlm.js`) remains free of third-party npm runtime dependencies and uses built-in Node.js (`>= 18.0.0`) APIs.
2. **Strict Guest Session Isolation for `itag 251`**:
   - Any changes to `src/innertube.js` must preserve strict isolation for `itag 251` (`TV_GUEST_SABR_251` with anonymous Guest `visitorData` and zero account tokens/cookies).
3. **Constant $O(1)$ Memory in Live Streams**:
   - Live streaming paths (`createSabrAudioStream`) must never retain emitted media clusters in memory (`retainClusters: false`) and must respect Node.js `Readable` stream backpressure.
4. **Rust Engine and CLI**:
   - The native implementation lives in `sdks/rust`; the CLI lives in `crates/ytdlm-cli`. Use Rust 1.89 or newer and keep protocol, WebM, and stream buffers bounded. Rust-owned unsafe code is denied by workspace lints.

---

## 3. Development & Pull Request Workflow

1. **Fork & Clone** the repository:
   ```bash
   git clone https://github.com/DarkCreative1/ytdlm-rust.git
   cd ytdlm-rust
   ```
2. **Run the Verification Suites**:
   Before submitting a Pull Request, run the suites for the parts you changed. Rust changes should pass:
   ```bash
   cargo fmt --all -- --check
   cargo test --workspace --all-features
   cargo check --workspace --all-features
   ```
   JavaScript changes should pass the metadata, stream, and HTTP checks. These checks use the network and depend on external service availability:
   ```bash
   npm test
   ```
3. **Commit Messages**:
   Use clear, concise English commit messages (e.g., `fix(protobuf): follow UMP part 43 SabrRedirect URLs`, `feat(sdk-rust): add loop parameter to spawn_stream`).

---

## 4. Contributor License

Contributions are distributed under the project's **[GNU General Public License v3.0](./LICENSE)**. The original MIT license notice is preserved in [LICENSE-MIT](./LICENSE-MIT). See [DISCLAIMER.md](./DISCLAIMER.md) for the project usage notice.
