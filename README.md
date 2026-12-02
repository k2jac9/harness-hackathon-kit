# Harness Hackathon Kit

A clean-room starter kit for coding-agent competitions and rapid software delivery.

This repository is intentionally generic. It demonstrates disciplined engineering practices without containing private agent prompts, orchestration logic, proprietary memory systems, internal benchmarks, datasets, or research implementations.

**Licensing:** No open-source license has been selected or granted yet. Public visibility does not grant permission to reuse, redistribute, or publish derivative works. See [docs/LICENSING.md](docs/LICENSING.md) before contributing or incorporating this code elsewhere.

## Quick start

Requirements: stable Rust toolchain, Git, and (optionally) Docker.

```bash
git clone https://github.com/k2jac9/harness-hackathon-kit.git
cd harness-hackathon-kit
bash scripts/verify.sh
```

Run the first Harness Arena example with `cargo run -- validate examples/challenges/hello-rust.json` and `cargo run -- score examples/challenges/hello-rust.json examples/results/sample-run.json`. See [docs/HARNESS_ARENA.md](docs/HARNESS_ARENA.md) for the evaluation contract. Validate the example multi-agent workflow with `cargo run -- workflow validate examples/workflows/feature-delivery.json`. Use `workflow claim`, `workflow complete`, and `workflow replay` for a local JSONL log, or the `workflow db-*` commands for transactional SQLite-backed coordination with atomic claims, five-minute leases, heartbeats, and expired-worker recovery. See [docs/MULTI_AGENT_COORDINATION.md](docs/MULTI_AGENT_COORDINATION.md) for commands and the coordination safety model. Validate a digest-pinned execution contract with `cargo run -- runner validate examples/execution/spec.json`; this checks the request only and does not execute it. Render a redacted Podman + gVisor launch plan with `cargo run -- runner plan examples/execution/no-input-spec.json /usr/bin/podman /usr/bin/runsc /etc/harness-arena/seccomp.json`; this is a plan only, not execution or host attestation. For artifact-bearing specs, use `cargo run -- runner stage-plan examples/execution/with-input-spec.json examples/artifacts /var/lib/harness/staging /usr/bin/podman /usr/bin/runsc /etc/harness-arena/seccomp.json`; inputs are resolved beneath the trusted root, SHA-256 verified, copied to a private staging directory, and mounted read-only. The command still does not execute workloads. The execution backend interface fails closed unless the backend advertises every required isolation capability, including read-only rootfs, non-root execution, seccomp, dropped capabilities, no host mounts, and PID/user namespaces. An experimental local Podman + gVisor backend is now wired behind an explicit environment-variable opt-in; it requires host preflight and a pre-pulled digest-pinned image. It is not a production security certification and must not be used for untrusted workloads before compatible-host integration and adversarial testing. The provider-neutral worker adapter can be exercised with `cargo run -- adapter mock examples/protocol/worker-request.json`. The worker contract can be validated with `cargo run -- protocol validate-request examples/protocol/worker-request.json` and `cargo run -- protocol validate-response examples/protocol/worker-request.json examples/protocol/worker-response.json`.

Start from the task brief in [templates/TASK_BRIEF.md](templates/TASK_BRIEF.md). Keep the implementation small, make requirements testable, and run verification after every meaningful change.

## Repository map

- `AGENTS.md`: public, generic instructions for coding agents.
- `docs/COMPETITION_PLAYBOOK.md`: event-day operating checklist.
- `docs/IP_BOUNDARIES.md`: disclosure and clean-room rules.
- `docs/LICENSING.md`: current licensing status and decision gate.
- `docs/REPOSITORY_GOVERNANCE.md`: intended branch-protection and repository policy.
- `src/` and `tests/`: Rust application and tests.
- `docs/HARNESS_ARENA.md`: evaluation contract, score model, and trust boundaries.
- `docs/MULTI_AGENT_COORDINATION.md`: role boundaries, task DAG, and handoff gates.
- `src/coordination.rs`: deterministic workflow validation and ready-task reporting.
- `src/event_log.rs`: append-and-sync JSONL event log with replayed task state.
- `src/sqlite_store.rs`: transactional SQLite event store with atomic multi-process claims.
- `src/worker_protocol.rs`: versioned provider-neutral worker request, response, artifact, and evidence contracts.
- `src/worker_adapter.rs`: provider adapter trait, validated dispatch boundary, structured errors, and deterministic mock adapter.
- `src/execution_runner.rs`: digest-pinned execution contract, isolation capability gate, measurement checks, and fail-closed validation.
- `src/execution_registry.rs`: durable local SQLite execution journal and constrained lifecycle state transitions.
- `src/recovery.rs`: bounded orphan recovery that verifies Harness Arena ownership labels and removes by immutable container ID.
- `src/podman_backend.rs`: explicitly opt-in local Podman + gVisor backend; experimental, not production-certified.
- `src/artifact_staging.rs`: trusted-root artifact resolution, SHA-256 verification, bounded staging, and read-only copies.
- `src/podman_runsc.rs`: hardened Podman + gVisor launch-plan builder with explicit container names.
- `src/output_capture.rs` and `src/process_supervisor.rs`: bounded concurrent output capture, deadline/overflow supervision, ownership-verified termination, result conversion, and registry-backed finalization.
- `src/cgroup_v2.rs` and `src/cgroup_discovery.rs`: strict kernel cgroup v2 snapshots and Podman container-to-cgroup resolution.
- `src/process_supervisor.rs`: bounded process output, deadline/output enforcement, live cgroup sampling, container lifecycle reconciliation, and conversion into execution results.
- `src/host_preflight.rs`: non-executing Linux host readiness checks for rootless Podman, gVisor, seccomp, user namespaces, subordinate IDs and cgroup v2.
- `examples/challenges/` and `examples/results/`: synthetic challenge and sample score input.
- `scripts/verify.sh`: formatting, linting, and test gate.
- `scripts/sanitize-logs.py`: best-effort redaction helper; not a guarantee of safety.
- `.github/workflows/ci.yml`: repeatable CI checks.

## Security and privacy

Never commit credentials, personal data, private prompts, raw agent transcripts, customer data, private repositories, or internal research. Use a separate account/session and isolated workspace for competitions. Review every file and every transcript manually before publishing.

The log sanitizer is only a convenience. It cannot reliably detect every secret or sensitive detail.

## License

No open-source license has been applied yet. Public visibility does not itself grant permission to reuse, modify, or redistribute this repository. Choose a license deliberately before inviting external reuse.


## Execution lifecycle durability

The local execution registry persists launch intent, deterministic container ownership, state transitions, timestamps, and terminal outcomes in SQLite WAL with full synchronous durability. The `execute_registered` supervisor entry point writes the record before attempting launch and leaves ambiguous failures unresolved for reconciliation. The registry is local-host state; do not share its SQLite file across Cloud Run instances.

Run the bounded recovery sweep explicitly after a host restart or interrupted worker:

```bash
cargo run -- runner recover .harness-arena/executions.sqlite /usr/bin/podman 2000
```

Recovery acquires an exclusive kernel advisory lock, then considers only unresolved registry records. It verifies the recorded owner using PID, process start time, and boot ID before acting; checks both Harness Arena ownership labels; removes by immutable container ID; verifies absence; and records a failed terminal outcome because the original exit status cannot be trusted after interruption. Missing containers are reconciled as failed launch intents. Containers not present in the registry are never enumerated or removed. The lock is automatically released if the recovery process exits or crashes. The command reports records it could not safely reconcile and exits non-zero in that case. The database and lock file are private to the runner account.

This is an operator-invoked recovery primitive, not yet an automatically supervised daemon. The real Podman + gVisor execution path remains disabled pending compatible-host integration tests and end-to-end security verification.


## Experimental local sandbox execution

The local execution path is available for controlled host testing, but it is deliberately disabled unless the operator sets `HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER=1`. Host preflight and local image checks have fixed deadlines and bounded output. It refuses to pull missing images, rejects symlinked artifact roots, resolves each artifact path component through no-follow directory descriptors, bounds hashing and copies, makes the staging root private (0700), stages and hashes `artifact://` inputs, persists launch intent before creating staged files, verifies container ownership labels before termination, and cleans staged inputs only after termination is confirmed. The SQLite registry file is restricted to mode 0600 and rejects symlink paths. Podman is forced into local mode and runs with an explicit host-environment allowlist and fixed system PATH. Workload environment values are passed to the container rather than the host Podman process; because they are represented as command arguments, the execution spec must contain non-secret values only. Printed launch plans and debug output redact those values. The result returns retained stdout and stderr as lowercase hex in `stdout_hex` and `stderr_hex`, with independent `stdout_truncated` and `stderr_truncated` flags. The combined output allowance is capped at 8 MiB.

Example command (use real absolute paths and a locally pre-pulled digest-pinned image in the execution spec):

```bash
HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER=1 cargo run -- runner execute \
  examples/execution/no-input-spec.json \
  examples/artifacts \
  /var/lib/harness/staging \
  /usr/bin/podman \
  /usr/bin/runsc \
  /etc/harness-arena/seccomp.json \
  .harness-arena/executions.sqlite
```

For recovery after an interrupted run, include the same staging root so the bounded recovery pass can retry artifact cleanup:

```bash
cargo run -- runner recover \
  .harness-arena/executions.sqlite \
  /usr/bin/podman \
  2000 \
  /var/lib/harness/staging
```

The manual integration smoke test requires Linux, rootless Podman, gVisor, a seccomp profile, subordinate UID/GID ranges, cgroup v2, and a pre-pulled digest-pinned image containing `/bin/true`:

```bash
TEST_IMAGE='registry.example/test@sha256:<64-lowercase-hex-digest>' \
  bash scripts/integration-podman-runsc.sh
```

This backend is experimental. A passing host preflight and green CI tests are not a security attestation. Real Podman + gVisor integration, escape/resource-exhaustion/network/filesystem adversarial tests, a supervised startup recovery daemon, and independent review remain release gates. The registry is local SQLite and must not be shared by multi-host Cloud Run workers; a hosted deployment needs transactional shared state (for example Cloud SQL/PostgreSQL) and managed artifact storage.
