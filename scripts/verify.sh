#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

command -v cargo >/dev/null 2>&1 || {
  echo "error: Rust/Cargo is required (install via https://rustup.rs)." >&2
  exit 1
}

echo "==> Formatting"
cargo fmt --all -- --check

echo "==> Clippy"
cargo clippy --all-targets --all-features -- -D warnings

echo "==> Tests"
cargo test --all-targets --all-features

echo "==> Artifact staging CLI smoke test"
STAGING_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGING_DIR"' EXIT
cargo run --quiet -- runner validate examples/execution/with-input-spec.json
cargo run --quiet -- runner stage-plan \
  examples/execution/with-input-spec.json \
  examples/artifacts \
  "$STAGING_DIR" \
  /usr/bin/podman \
  /usr/bin/runsc \
  /etc/harness-arena/seccomp.json

echo "All verification gates passed."
