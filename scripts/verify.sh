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

echo "All verification gates passed."
