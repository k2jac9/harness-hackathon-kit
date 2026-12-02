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

echo "==> Shell syntax"
bash -n scripts/verify.sh scripts/integration-podman-runsc.sh scripts/configure-branch-protection.sh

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

echo "==> Artifact cleanup CLI smoke test"
cargo run --quiet -- runner cleanup-artifacts "$STAGING_DIR" artifact-staging-example

echo "==> Experimental runner requires explicit opt-in"
if env HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER=0 cargo run --quiet -- runner execute \
  "$ROOT/examples/execution/no-input-spec.json" \
  "$ROOT/examples/artifacts" \
  "$STAGING_DIR" \
  /usr/bin/podman \
  /usr/bin/runsc \
  /etc/harness-arena/seccomp.json \
  "$STAGING_DIR/executions.sqlite" >/dev/null 2>&1; then
  echo "error: experimental runner accepted a disabled opt-in" >&2
  exit 1
fi

echo "All verification gates passed."
