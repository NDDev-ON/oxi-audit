# Contributing to `oxi-audit`

Contributions are licensed under the [Apache License 2.0](LICENSE). Preserve
[NOTICE](NOTICE) and use synthetic examples and test data.

## Development

Use the [pinned Rust toolchain](rust-toolchain.toml) with Rustfmt and Clippy.
Install Docker for the PostgreSQL 19 suite. The full checks also use `just`,
`cargo-deny`, `gitleaks`, `actionlint` and Python 3.11 or newer.

- Run `just test-unit` to run unit tests and compile the integration suite without Docker.
- Run `just test` to include the PostgreSQL tests. Each test manages its own container.
- Run `just test-one hardening` to run the hardening tests alone.
- Run `just verify` from a clean checkout before opening a pull request.

## Changes

Start a topic branch from `main`. Sign each commit with `git commit -S`, use
Conventional Commits and open a pull request against `main`.

Keep the library free of unsafe code, lint suppressions, `unwrap()`, `expect()`
and `panic!()`.

Applied SQL migrations are checksummed. Add a new migration and register it in
`src/migrations.rs` for schema changes. Cover changes to privileges, transaction
boundaries, retention or isolation with real PostgreSQL tests under `tests/it/`.
Report suspected vulnerabilities through the [security policy](SECURITY.md).

## Dependencies and releases

Use Rustls with AWS-LC. The dependency graph must exclude `openssl`,
`openssl-sys`, `native-tls`, `ring` and `rsa`.
The OSI-approved license allowlist contains `Apache-2.0`, `MIT`, `BSD-3-Clause`,
`ISC`, `Unicode-3.0` and `Zlib`. The only exception permits `CDLA-Permissive-2.0`
for the Mozilla root CA data in `webpki-roots`.
Run `cargo deny check bans licenses sources -D warnings` after dependency changes.

CI uses GitHub-hosted `ubuntu-24.04` and `macos-26` runners. We distribute
`oxi-audit` exclusively through GitHub Releases and do not publish to `crates.io`.
Manual runs build a read-only preview. Only a verified signed version tag can
start publication. Check SLSA provenance with `gh attestation verify` for the
crate, third-party notices and checksum file as shown in the [README](README.md#dependencies-and-releases).
