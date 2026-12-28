# Oxi Audit (`NDDev-Technocracy-OpenNetwork/oxi-audit`)

`oxi-audit` is an Apache-2.0 Rust library for transactional PostgreSQL audit logs.
The database captures changes. Rust installs the schema, manages privileges and
retention, reads entries and records notes.

## Commands

- `just fix` formats Rust sources.
- `just check-hygiene` checks formatting, Rust attributes, dependencies, workflows and secrets.
- `just check` adds Clippy, rustdoc and cargo-deny.
- `just test-unit` runs library tests and compiles all test targets without Docker.
- `just test` adds real PostgreSQL 19 container tests.
- `just test-one <name>` selects integration tests by name.
- `just build` builds the library.
- `just verify` runs checks, tests, the build, packaging and third-party notice generation.

## Engineering rules

1. Use signed Conventional Commits on a topic branch and open pull requests against `main`.
2. Forbid unsafe code and lint suppressions in `src/`. Avoid `unwrap()`, `expect()` and
   `panic!()` in library code. Keep `openssl`, `openssl-sys`, `native-tls`, `ring` and
   `rsa` out of the dependency graph.
3. Preserve atomic writes, tenant isolation and least privilege. Keep `settings::ALL`
   in sync with the SQL. A cross-tenant transaction requires both a grant and explicit scope.
4. Keep applied SQL migrations immutable. Add migrations in order and register them in
   `src/migrations.rs`. Prove database changes with the real PostgreSQL tests in `tests/it/`.
5. Keep documentation and fixtures in English, use synthetic data, preserve `LICENSE`
   and `NOTICE`, and resolve all cargo-deny warnings.

## Dependencies and releases

The OSI-approved license allowlist contains `Apache-2.0`, `MIT`, `BSD-3-Clause`,
`ISC`, `Unicode-3.0` and `Zlib`. The only exception permits `CDLA-Permissive-2.0`
for the Mozilla root CA data in `webpki-roots`.
Keep the exception scoped to that package in `deny.toml` and use Rustls with AWS-LC.

CI uses GitHub-hosted `ubuntu-24.04` and `macos-26` runners. We distribute
`oxi-audit` exclusively through GitHub Releases and do not publish to `crates.io`.
Keep manual release runs read-only. Verify SLSA provenance with
`gh attestation verify` for the crate, notices and checksums before publication.
