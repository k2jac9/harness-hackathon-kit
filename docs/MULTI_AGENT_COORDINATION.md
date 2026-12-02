# Multi-agent coordination

Harness Arena models a feature workflow as a directed acyclic graph (DAG) of tasks assigned to narrowly scoped agent roles.

## Roles and review gates

- **Planner:** turns the task brief into bounded work and acceptance criteria.
- **Implementer:** changes code within the agreed scope.
- **Reviewer:** independently reviews the implementation and its risks.
- **Tester:** runs acceptance checks and regression tests.

An implementation task must name a distinct reviewer and have a dependent review task assigned to that reviewer. Testing tasks must depend on a review task. The implementer cannot review its own work.

## Workflow contract

Each workflow declares unique agent IDs and tasks. Tasks declare a role, assignee, and dependencies. The validator checks role-to-agent compatibility, duplicate IDs, missing dependencies, self-dependencies, cycles, review assignment, and test-after-review ordering.

```bash
cargo run -- workflow validate examples/workflows/feature-delivery.json
cargo run -- workflow ready examples/workflows/feature-delivery.json
```

## Event log

Task progress is recorded as newline-delimited JSON (JSONL). Each event has a monotonically increasing sequence, workflow ID, task ID, assigned agent ID, event kind, and optional evidence references or failure note.

Supported transitions:

- `pending → claimed`
- `claimed → completed` (requires one or more non-empty evidence references)
- `claimed → failed` (requires a failure note)
- `failed → claimed` (retry; increments the attempt count)

A task can be claimed only by its declared assignee and only after all dependencies are complete. Only the agent holding the active claim can complete or fail it. Completed tasks cannot be claimed again. Replay validates the entire event sequence and reconstructs task status, attempts, and evidence references. Pass the event log to `workflow ready` to compute the next runnable frontier from replayed state; failed tasks with completed dependencies become eligible for retry.

Example progression:

```bash
WORKFLOW=examples/workflows/feature-delivery.json
EVENTS=.harness-arena/workflow.jsonl

cargo run -- workflow claim "$WORKFLOW" "$EVENTS" plan planner
cargo run -- workflow complete "$WORKFLOW" "$EVENTS" plan planner-1 artifact://plan.md

cargo run -- workflow claim "$WORKFLOW" "$EVENTS" implement builder
cargo run -- workflow complete "$WORKFLOW" "$EVENTS" builder artifact://patch.diff

cargo run -- workflow claim "$WORKFLOW" "$EVENTS" review reviewer
cargo run -- workflow complete "$WORKFLOW" "$EVENTS" review reviewer-1 artifact://review.json

cargo run -- workflow claim "$WORKFLOW" "$EVENTS" verify tester
cargo run -- workflow complete "$WORKFLOW" "$EVENTS" verify tester-1 artifact://test-report.json

cargo run -- workflow ready "$WORKFLOW" "$EVENTS"
cargo run -- workflow replay "$WORKFLOW" "$EVENTS"
```

Use the agent IDs declared in the workflow manifest; the names above illustrate the command shape and must match the actual manifest.

The JSONL event log is append-only through the CLI: writes are appended and flushed to disk before success is returned. Replay rejects malformed JSON, blank lines, sequence gaps, workflow mismatches, invalid transitions, unauthorized agents, missing dependencies, and completions without evidence references.

## Transactional SQLite store

For concurrent local processes, use the SQLite-backed commands. Each state-changing operation runs inside a SQLite `BEGIN IMMEDIATE` transaction. This serializes competing claims, validates the proposed transition against the event history, and commits the event atomically. WAL mode and full synchronous durability are enabled. Claims create five-minute leases; workers renew them with `db-heartbeat`. A read or write operation reconciles expired leases into failure events, making abandoned tasks eligible for retry. Completion and failure require the current unexpired lease. The same event replay logic is used by both storage backends.

```bash
WORKFLOW=examples/workflows/feature-delivery.json
DB=.harness-arena/workflows.sqlite

cargo run -- workflow db-claim "$WORKFLOW" "$DB" plan planner
cargo run -- workflow db-heartbeat "$WORKFLOW" "$DB" plan planner
cargo run -- workflow db-complete "$WORKFLOW" "$DB" plan planner artifact://plan.md
cargo run -- workflow db-ready "$WORKFLOW" "$DB"
cargo run -- workflow db-replay "$WORKFLOW" "$DB"
```

SQLite claims and lease updates are atomic across processes sharing the same database file on a supported local filesystem. This is still a single-host coordination backend, not a distributed multi-host service. SQLite should not be placed on an arbitrary network filesystem. For multi-host execution, move the coordinator to a managed transactional database and add authenticated worker identities and server-side authorization.

**Current storage boundary:** two local persistence backends are available, with different concurrency guarantees:

- **JSONL event log:** append-only through the CLI and suitable for single-process workflows. It is not safe for concurrent writers and does not provide transactional multi-process claims.
- **SQLite workflow store:** uses `BEGIN IMMEDIATE`, WAL mode, full synchronous durability, and five-minute leases to serialize state transitions across local processes sharing a supported local filesystem. This is a single-host backend, not a distributed multi-host coordinator. Do not place the database on an arbitrary network filesystem.

Neither backend is a cryptographically tamper-evident ledger. Evidence references are recorded but are not fetched or independently verified by the coordination store. A hosted multi-host coordinator still requires a managed transactional database, authenticated worker identities, server-side authorization, and independently verified artifact storage.

## Coordination safety rules

1. Give each role only the context and tools needed for its task.
2. Treat agent messages, patches, logs, and tool output as untrusted input.
3. Pass artifact references and concise handoff summaries rather than entire conversation histories.
4. Require the reviewer to inspect the actual diff and evidence, not the implementer's self-assessment.
5. Require tests to run after review and against the candidate commit.
6. Keep secrets out of prompts, task payloads, logs, and artifacts.
7. Gate external actions, deployments, and destructive operations behind explicit human approval.

The public harness remains provider-neutral. Agent dispatch, sandboxed execution, evidence verification, distributed leases, and Google Cloud deployment are separate milestones. Keep private prompts, orchestration policies, memory implementations, and internal benchmarks outside this repository.


## Provider-neutral worker protocol

The worker protocol is a versioned boundary between the coordinator and execution adapters. Version 1 defines:

- **WorkerRequest:** request/workflow/task identifiers, worker identity and role, task instructions, input artifact references, deadline, and resource limits.
- **WorkerResponse:** matching correlation identifiers, terminal status, output artifacts, evidence, execution timestamps, and an optional error.
- **ArtifactRef:** URI, SHA-256 digest, media type, and byte size.
- **Evidence:** a typed explanation linked to an integrity-described artifact.

Validate the request before dispatch. Validate the response against the original request before accepting it. Correlation identifiers must match, timestamps must be valid and within the deadline, and successful work must return an artifact or evidence. Artifact references accept only `artifact://` and `https://` schemes; local file paths and path traversal segments are rejected. Unknown JSON fields are rejected to make schema drift visible.

```bash
cargo run -- protocol validate-request examples/protocol/worker-request.json
cargo run -- protocol validate-response examples/protocol/worker-request.json examples/protocol/worker-response.json
```

The protocol deliberately contains no provider SDK types, shell commands, executable payloads, credentials, or private orchestration policy. Provider adapters translate their native request/response formats at this boundary. Artifact digests are validated for format here; the artifact store must verify the actual bytes before use. The validator checks reported output size and elapsed wall time against the request limits, but these are still worker-reported values. A future isolated runner must enforce actual CPU, memory, wall time, and output limits at the operating-system or container boundary. This module validates contracts only; it does not dispatch workers or execute untrusted code.


## Worker adapter interface

Provider integrations implement the Rust `WorkerAdapter` trait:

- `provider()` returns a stable provider identifier.
- `execute(&WorkerRequest)` maps the neutral request into a provider call and maps the result back into `WorkerResponse`.
- `execute_validated` validates the request before dispatch and validates the returned response against the original request before accepting it.

Adapter failures use a structured error kind, message, and retryability flag. Provider-specific SDK objects, credentials, and transport details stay inside the adapter implementation; they do not enter the protocol types.

The included `MockAdapter` is deterministic and performs no network access, model inference, shell execution, or task execution. It exists to exercise the adapter contract:

```bash
cargo run -- adapter mock examples/protocol/worker-request.json
```

This is an interface and test harness, not yet a live provider integration. A production adapter must handle provider timeouts, cancellation, rate limits, idempotency, secret injection, and provider-specific safety controls. Its output still passes through the same protocol validator.


## Isolated execution boundary

The execution runner defines a provider-neutral contract for workloads that must run outside the coordinator. An execution specification includes:

- An OCI image pinned by SHA-256 digest; mutable tags are rejected.
- Direct argument-vector invocation rather than a shell command string. Shell interpreters are rejected as entrypoints.
- Explicit environment values; credentials must be injected by the trusted backend, not placed in task payloads.
- Artifact-backed input mounts with unique absolute container targets. Inputs must be mounted read-only by the backend after digest verification.
- Positive CPU, memory, wall-time, process-count, and output limits.
- Network policy set to deny by default.

Before dispatch, `execute_isolated` validates the specification and requires the backend to advertise enforcement for immutable images, CPU, memory, wall time, process count, output size, read-only inputs, and default-deny network isolation. It also requires a read-only root filesystem, non-root execution, no-new-privileges, seccomp, all Linux capabilities dropped, no host mounts, and dedicated PID and user namespaces. Missing even one capability blocks dispatch. It then checks the backend's measured result against the requested limits. A backend that cannot provide every capability is rejected before execution.

`UnavailableBackend` intentionally executes nothing and demonstrates fail-closed behavior. The `runner validate` CLI command validates a spec without running it. The test backend is synthetic and exists only to exercise the interface. The `runner plan` command renders a redacted, argv-only rootless Podman + gVisor launch plan for a spec with no artifact inputs:

```bash
cargo run -- runner plan examples/execution/no-input-spec.json /usr/bin/podman /usr/bin/runsc /etc/harness-arena/seccomp.json
```

The plan includes digest-pinned local images, gVisor OCI runtime selection, gVisor network isolation and OCI seccomp, Podman network denial, read-only root filesystem, non-root UID/GID, automatic user namespace, dropped capabilities, no-new-privileges, CPU/memory/PID limits, and a wall-time timeout. Environment values are redacted in CLI output. The plan command does not execute workloads or probe the host. Artifact staging, bounded process supervision, host preflight, durable execution records, ownership-verified termination, and retryable artifact cleanup are now connected through an experimental local Podman + gVisor backend. The backend is exposed through an explicitly opt-in CLI command, but remains untrusted for production execution until compatible-host integration testing and adversarial security verification are complete. Its capability declarations reflect requested runtime configuration and host preflight checks; they are not cryptographic attestation.

**Important security boundary:** capability declarations are assertions made by a backend implementation, not cryptographic proof that it enforces isolation. This repository now includes an experimental local Podman + gVisor backend, but it is not production-certified. Do not run untrusted code until it has been independently tested against host escape, privilege escalation, resource exhaustion, filesystem access, namespace isolation, seccomp enforcement, and network egress. The coordinator must never mount a host container socket or execute agent-provided shell strings.


### Verified artifact staging

Artifact-bearing specs must use `runner stage-plan`, not `runner plan`. The staging layer accepts only normalized `artifact://` paths beneath an administrator-controlled source root; the source-root path itself must not be a symlink. It rejects traversal, encoded path syntax, symlinks at every path component, non-regular files, digest mismatches, files larger than 512 MiB, and input sets larger than 1 GiB. File opens walk relative to an already-open directory descriptor with `openat`, `O_NOFOLLOW`, and non-blocking final opens, closing parent-component symlink races and avoiding hangs on special files. Hashing and copying enforce hard byte limits even if a source file changes while being staged. The staging root must be owned by the runner account and is secured to mode 0700; each per-execution directory is also private. Verified bytes are copied, re-hashed after copying, and made read-only before the launch plan receives a bind mount. The planner checks that each mount remains beneath the supplied staging root and emits read-only, private bind mounts.

Example:

```sh
cargo run -- runner stage-plan \
  examples/execution/with-input-spec.json \
  examples/artifacts \
  /var/lib/harness/staging \
  /usr/bin/podman \
  /usr/bin/runsc \
  /etc/harness-arena/seccomp.json
```

This command stages files and prints a launch plan; it does not start Podman or execute the workload. The source and staging roots must be provisioned and writable only by the trusted runner service. The experimental local execution command separately invokes the bounded supervisor, which drains stdout and stderr under one shared retention budget, watches the wall-time deadline, and verifies container ownership before termination. Host preflight and local-image checks also use fixed deadlines; preflight output is capped. It fails closed when termination cannot be confirmed. A durable local registry records launch intent and recovery retries orphan cleanup and staged-artifact removal. This remains an experimental local path, not a production sandbox.


### cgroup v2 measurement foundation

The `cgroup_v2` module reads kernel-maintained `memory.current`, `memory.peak`, `pids.current`, `pids.peak`, `cpu.stat`, `memory.events`, and `pids.events` counters. It rejects missing or malformed files rather than reporting fabricated zeroes. Read a cgroup directory with `cargo run -- runner cgroup-snapshot <container-cgroup-directory>`. During live execution the supervisor attempts discovery and sampling every 50 ms and includes the last successful sample in measurements. Short-lived containers can exit before a valid sample exists; missing data remains unavailable, not zero. In particular, `pids.current` is a point-in-time count while `pids.peak` is the historical peak counter.


### Bounded output capture primitive

The `output_capture` module provides concurrent stdout/stderr readers that share one byte budget. It retains at most the configured total, continues draining both pipes to avoid child-process deadlocks, and exposes an overflow flag. The process supervisor consumes the overflow flag, requests ownership-verified container termination, and refuses finalization when termination cannot be confirmed. The local experimental backend uses this path and returns the retained stdout/stderr bytes inline as lowercase hexadecimal fields, along with per-stream truncation flags. The combined retained output allowance is capped at 8 MiB. These outputs are part of the execution result, not yet persisted as durable content-addressed artifacts.


### Supervised Podman process primitive

The `process_supervisor` module starts the prepared Podman command directly (no shell), passes declared workload environment entries as explicit container arguments (never as host-process environment variables), captures stdout and stderr on separate reader threads, and applies one shared retained-output budget. Podman control commands use local mode and a clean host environment allowlist. It monitors the wall-time deadline and uses the plan's ownership-verified immutable container ID with `podman kill` when a live workload exceeds a limit. A failed termination request is surfaced as an error; it is never reported as a confirmed stop. It discovers and samples the actual container cgroup while the workload is running. The public `runner execute` command connects this supervisor to an explicitly opt-in local `ExecutionBackend`. The generic capability gate remains fail-closed for backends that do not advertise every required control. This sole concrete backend remains experimental and local-only, not a production security boundary.


### Linux host preflight and container cgroup discovery

Run the non-executing host checks before attempting to enable a worker:

```bash
cargo run -- runner preflight /usr/bin/podman /usr/bin/runsc /etc/harness-arena/seccomp.json
```

The report checks executable paths, seccomp JSON readability, rootless user-namespace mapping, user-namespace availability, subordinate UID/GID ranges, cgroup v2 CPU/memory/PID controllers, and Podman's reported rootless and cgroup-v2 configuration. Podman and runsc probes have a 10-second deadline and bounded captured output. A failed check exits non-zero. This is a host readiness report, not a security certification; it does not launch a test workload or prove that Podman actually applies every requested OCI setting.

For an already-running container, resolve its cgroup directory through Podman inspect plus the host's procfs/mountinfo, then read kernel-maintained counters:

```bash
cargo run -- runner cgroup-container /usr/bin/podman <container-name>
```

The resolver accepts only a simple container name, requires a unified cgroup v2 entry, resolves paths beneath a cgroup2 mount, and requires the cgroup metrics files. The supervisor attempts cgroup discovery and a kernel snapshot every 50 ms while Podman is running. Its result carries the last successful snapshot, including memory and process peaks, current process count, CPU usage and OOM/limit event counters. The snapshot remains optional because very short workloads can exit before a cgroup is observable, and Podman `--rm` may remove the cgroup before the final read. Missing data is never replaced with zero. These best-effort measurements are integrated into the experimental local execution command, but need compatible-host verification before they can be relied on operationally.


## Supervised execution results and cleanup reconciliation

The Podman supervisor converts its bounded stdout/stderr capture and last successful cgroup v2 sample into the shared `ExecutionResult` contract. Retained stdout and stderr are returned as lowercase hex in `stdout_hex` and `stderr_hex`; `stdout_truncated` and `stderr_truncated` indicate per-stream truncation. The combined output allowance is capped at 8 MiB.

- `output_bytes` is the total number of bytes observed across stdout and stderr, including bytes discarded after the retention cap.
- `peak_memory_bytes`, `process_count`, `cpu_usage_usec`, and `oom_kill_events` are optional. They remain unavailable when the kernel cgroup could not be sampled; unavailable values are never reported as zero.
- `memory_limit_exceeded` is derived from cgroup memory-limit and OOM-kill event counters.
- Finalization refuses to produce an execution result if container termination is unresolved.

When a real `podman run` client exits, the supervisor inspects the named container. A stopped or already-removed container is reconciled as complete; a still-running container is terminated and its stopped/removed state must be confirmed. An ambiguous inspect result is treated as unresolved. This protects the result boundary against a Podman client exiting independently of the container lifecycle.

This reconciliation is a local synchronous safeguard. The durable execution registry now persists launch intent and deterministic container identity before workload launch. The explicit recovery command can later reconcile unresolved records, verify ownership labels, terminate only registered containers by immutable ID, and retry staged-artifact cleanup. Recovery is still an operator-invoked bounded CLI operation, not an automatically supervised daemon; a host crash can leave a container until the recovery command or a service supervisor runs it. Live Podman/gVisor integration and adversarial tests remain release gates.


## Durable execution records and recovery

The execution registry is separate from workflow task leases. Its database is a regular, non-symlink file owned by the runner account with mode 0600. It records a deterministic `harness-<24 lowercase hex>` container name, owner PID, owner process start time, and kernel boot ID, and commits a `prepared` launch intent before the supervisor attempts to start Podman. State transitions are constrained to:

- `prepared → running`
- `prepared/running → terminating`
- `prepared/running/terminating → succeeded/failed`

Terminal records cannot be rewritten. A successful record requires exit code 0 and no failure reason. Failed records require a bounded, non-empty reason. The SQLite database uses WAL and `synchronous=FULL`, and is strictly a local single-host registry.

The explicit recovery command is:

```bash
cargo run -- runner recover .harness-arena/executions.sqlite /usr/bin/podman 2000
```

Recovery first acquires an exclusive advisory lock on a private lock file, preventing concurrent sweepers; the kernel releases the lock automatically if the process exits or crashes. It reads only unresolved registry entries and checks whether the recorded owner is still the same process by comparing PID, process start time, and boot ID. A live owner, unknown legacy ownership, or unreadable process identity is fail-closed. For orphaned records, recovery validates the persisted container name, verifies both management and execution-digest labels, checks existence, removes only by immutable container ID, verifies absence, retries artifact cleanup, and then marks interrupted work failed. If ownership, Podman state, termination, or cleanup cannot be confirmed, the record remains unresolved and the command exits non-zero. Unregistered containers are not enumerated or touched.

Recovery is currently an explicit bounded CLI operation, not a continuously running daemon or automatic startup hook. A host crash can therefore leave containers until the operator or service supervisor runs recovery. The recovery command intentionally does not infer success from a missing container: an interrupted execution has no trustworthy exit status or evidence. SQLite remains unsuitable as shared state across multiple Cloud Run instances; a future multi-host deployment needs a transactional shared database such as Cloud SQL/PostgreSQL.


## Experimental local execution and release gate

The local Podman + gVisor backend is exposed as an explicitly opt-in command. Podman control calls force local mode (`--remote=false`) and remove ambient variables that can redirect Podman to a remote service or override its local configuration. Execution-spec environment values are passed to the container with explicit `--env=KEY=VALUE` arguments, not injected into the host Podman process; values are therefore non-secret by contract and redacted from diagnostic launch plans:

```bash
HARNESS_ARENA_ENABLE_EXPERIMENTAL_RUNNER=1 cargo run -- runner execute \
  <execution-spec.json> \
  <artifact-source-root> \
  <staging-root> \
  <podman-absolute-path> \
  <runsc-absolute-path> \
  <seccomp-profile> \
  <registry.sqlite>
```

Before execution, the command validates the spec and runs host preflight. The backend requires the exact digest-pinned OCI image to already exist locally; it will not pull images. Artifact inputs are staged from the trusted source root, digest-verified, and mounted read-only. The execution registry commits launch intent and tracks the lifecycle. Containers receive a management label and a full SHA-256 execution-identity label. The supervisor checks those labels before termination and signals the immutable container ID after verification. Staged files are removed only after container termination is confirmed. If execution or cleanup becomes ambiguous, the registry record remains unresolved.

The manual integration smoke test is:

```bash
TEST_IMAGE='registry.example/test@sha256:<64-lowercase-hex-digest>' \
  bash scripts/integration-podman-runsc.sh
```

The image must already be present locally and contain `/bin/true`. The script checks host preflight, executes that minimal workload, and runs an idempotent recovery sweep. It is intentionally not part of ordinary CI because hosted CI does not provide the same rootless Podman + gVisor host configuration.

Recovery and cleanup commands:

```bash
cargo run -- runner recover <registry.sqlite> <podman-absolute-path> <timeout-ms> [staging-root]
cargo run -- runner cleanup-artifacts <staging-root> <execution-id>
```

**This is not production-ready.** Host preflight is a readiness check, not a sandbox attestation. CI validates code paths and mocks, not kernel isolation. A compatible Linux host must still pass runtime integration tests for normal exit, timeout, output overflow, memory pressure, process exhaustion, network denial, filesystem confinement, cgroup measurement fidelity, and crash recovery. Independent security review is required before untrusted workloads are accepted. SQLite remains a single-host registry; multi-host deployment requires transactional shared state such as Cloud SQL/PostgreSQL and durable artifact storage.
