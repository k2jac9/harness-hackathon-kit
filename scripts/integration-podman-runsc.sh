#!/usr/bin/env bash
set -euo pipefail

# Manual Linux integration test. This intentionally requires an already-pulled,
# digest-pinned image containing /bin/true. It never pulls an image or enables
# the experimental backend unless the operator runs this script explicitly.

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

: "${TEST_IMAGE:?Set TEST_IMAGE to a pre-pulled OCI image pinned with @sha256:<64 lowercase hex>}"
PODMAN_BIN="${PODMAN_BIN:-/usr/bin/podman}"
RUNSC_BIN="${RUNSC_BIN:-/usr/bin/runsc}"
SECCOMP_PROFILE="${SECCOMP_PROFILE:-/etc/harness-arena/seccomp.json}"

case "$TEST_IMAGE" in
  *@sha256:*) ;;
  *)
    echo "error: TEST_IMAGE must be pinned by an immutable sha256 digest" >&2
    exit 2
    ;;
esac

for executable in "$PODMAN_BIN" "$RUNSC_BIN"; do
  [[ -x "$executable" ]] || {
    echo "error: executable not found or not executable: $executable" >&2
    exit 2
  }
done
[[ -f "$SECCOMP_PROFILE" && ! -L "$SECCOMP_PROFILE" ]] || {
  echo "error: seccomp profile must be a regular, non-symlink file: $SECCOMP_PROFILE" >&2
  exit 2
}

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
mkdir -p "$WORK_DIR/source" "$WORK_DIR/staging"
SPEC="$WORK_DIR/execution.json"
REGISTRY="$WORK_DIR/executions.sqlite"

TEST_IMAGE="$TEST_IMAGE" SPEC="$SPEC" python3 - <<'PY'
import json
import os

spec = {
    "execution_id": "podman-runsc-integration",
    "image": os.environ["TEST_IMAGE"],
    "argv": ["/bin/true"],
    "env": {},
    "inputs": [],
    "limits": {
        "cpu_millis": 1000,
        "memory_bytes": 268435456,
        "wall_time_ms": 15000,
        "max_processes": 32,
        "max_output_bytes": 65536,
    },
    "network": "deny",
}
with open(os.environ["SPEC"], "w", encoding="utf-8") as handle:
    json.dump(spec, handle)
    handle.write("\n")
PY

echo "==> Running host preflight"
cargo run --quiet -- runner preflight "$PODMAN_BIN" "$RUNSC_BIN" "$SECCOMP_PROFILE"

echo "==> Running one isolated /bin/true workload"
HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER=1 cargo run --quiet -- runner execute \
  "$SPEC" \
  "$WORK_DIR/source" \
  "$WORK_DIR/staging" \
  "$PODMAN_BIN" \
  "$RUNSC_BIN" \
  "$SECCOMP_PROFILE" \
  "$REGISTRY"

echo "==> Verifying recovery is idempotent and has no unresolved executions"
cargo run --quiet -- runner recover "$REGISTRY" "$PODMAN_BIN" 2000 "$WORK_DIR/staging"

echo "Integration run finished. This is a host-specific smoke test, not a security audit."
