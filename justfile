set shell := ["bash", "-euo", "pipefail", "-c"]

[private]
default:
    @just --list

# Format Rust sources
fix:
    cargo fmt --all

# Check formatting, Rust attributes, TLS dependencies, workflows and secrets
check-hygiene:
    cargo fmt --all -- --check
    @if grep -rnE '#!?[[:space:]]*\[[[:space:]]*(allow|expect)[[:space:]]*\(' src/; then echo "Forbidden lint override" >&2; exit 1; fi
    @if grep -rnE '(^|[^[:alnum:]_])unsafe([^[:alnum:]_]|$)' src/ tests/; then echo "Forbidden unsafe keyword" >&2; exit 1; fi
    @if grep -E '^name = "(openssl|openssl-sys|native-tls)"' Cargo.lock; then echo "Forbidden TLS dependency in Cargo.lock" >&2; exit 1; fi
    @tree="$(CARGO_TERM_COLOR=never cargo tree --all-features --target all --locked)"; if printf '%s\n' "$tree" | grep -E '(^|[[:space:]])(openssl|openssl-sys|native-tls|ring|rsa) v'; then echo "Forbidden TLS or cryptography dependency" >&2; exit 1; fi
    actionlint -color=false
    gitleaks dir --no-banner --redact=100 .

# Check the library, tests, documentation and dependency policy
check: check-hygiene
    cargo clippy --all-targets --locked -- -D warnings
    cargo clippy --lib --locked -- -D warnings -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
    cargo deny check licenses sources bans -D warnings

# Run unit tests and compile all test targets without Docker
test-unit:
    cargo test --lib --locked
    cargo test --tests --no-run --locked

# Include integration tests against PostgreSQL 19
test: test-unit
    docker pull postgres:19-alpine
    cargo test --test it --locked

# Run integration tests matching a name
[positional-arguments]
test-one name *args:
    cargo test --test it --locked -- "$@"

# Build the library
build:
    cargo build --locked

# Verify the release from a clean checkout
verify: check test build
    cargo package --locked
    python3 scripts/release-notices.py > /dev/null
