# Multi-agent coordination

Harness Arena models a feature workflow as a directed acyclic graph (DAG) of tasks assigned to narrowly scoped agent roles.

## Roles

- **Planner:** turns the task brief into bounded work and acceptance criteria.
- **Implementer:** changes code within the agreed scope.
- **Reviewer:** independently reviews the implementation and its risks.
- **Tester:** runs acceptance checks and regression tests.

An implementation task must name a distinct reviewer. The planner does not automatically approve implementation, and the implementer cannot review its own work.

## Workflow contract

Each workflow declares unique agent IDs and tasks. Tasks declare a role, assignee, and optional dependencies. The validator checks role-to-agent compatibility, duplicate IDs, missing dependencies, self-dependencies, cycles, and independent review assignment.

The CLI reports a deterministic topological order and the initial set of unblocked tasks:

```bash
cargo run -- workflow validate examples/workflows/feature-delivery.json
cargo run -- workflow ready examples/workflows/feature-delivery.json
```

The workflow manifest carries an explicit `completed_tasks` list. Update that list only after the relevant role has produced its required evidence; `ready` then returns tasks whose dependencies are complete. The validator rejects unknown or duplicate completions and completed tasks whose dependencies are not complete. This is a file-backed coordination primitive, not yet a durable event store: it does not dispatch agents, execute tools, or independently verify completion evidence.

## Coordination safety rules

1. Give each role only the context and tools needed for its task.
2. Treat agent messages, patches, logs, and tool output as untrusted input.
3. Pass artifact references and concise handoff summaries rather than entire conversation histories.
4. Require the reviewer to inspect the actual diff and evidence, not the implementer's self-assessment.
5. Require tests to run after review and against the candidate commit.
6. Keep secrets out of prompts, task payloads, logs, and artifacts.
7. Gate external actions, deployments, and destructive operations behind explicit human approval.

This module is a workflow contract and DAG validator, not a multi-agent runtime. Provider adapters, execution isolation, durable state, retries, and human approval UI are separate milestones.
