## Summary

<!-- Describe the change and the reason for it. Link related issues with "Fixes #123" when applicable. -->

## Changes

<!-- List the main implementation or documentation changes. -->

## Verification

<!-- List the checks you ran and their results. For network-dependent checks, mention any service availability issues. -->

- [ ] `cargo fmt --all -- --check` (Rust changes)
- [ ] `cargo check --workspace --all-features` (Rust changes)
- [ ] `cargo test --workspace --all-features` (Rust changes)
- [ ] `npm test` (JavaScript changes; requires network access)

## Checklist

- [ ] I followed [CONTRIBUTING.md](../CONTRIBUTING.md).
- [ ] I added or updated tests and documentation where appropriate.
- [ ] I removed credentials, cookies, tokens, and private user data.
- [ ] This change does not add DRM circumvention or unauthorized access.
- [ ] I used media in tests and examples that I am authorized to use.
