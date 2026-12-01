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

**Current storage boundary:** this is a local, single-writer JSONL log. It is not a multi-process transactional store, a cryptographically tamper-evident ledger, or a remote database. Evidence references are recorded but not fetched or independently verified. Do not share one event file between concurrent workers. A future hosted coordinator should move persistence behind a transactional store and use atomic claims/leases.

## Coordination safety rules

1. Give each role only the context and tools needed for its task.
2. Treat agent messages, patches, logs, and tool output as untrusted input.
3. Pass artifact references and concise handoff summaries rather than entire conversation histories.
4. Require the reviewer to inspect the actual diff and evidence, not the implementer's self-assessment.
5. Require tests to run after review and against the candidate commit.
6. Keep secrets out of prompts, task payloads, logs, and artifacts.
7. Gate external actions, deployments, and destructive operations behind explicit human approval.

The public harness remains provider-neutral. Agent dispatch, sandboxed execution, evidence verification, distributed leases, and Google Cloud deployment are separate milestones. Keep private prompts, orchestration policies, memory implementations, and internal benchmarks outside this repository.
