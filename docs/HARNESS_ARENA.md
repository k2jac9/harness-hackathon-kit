# Harness Arena

Harness Arena is a clean-room evaluation layer for coding-agent workflows. This milestone validates challenge manifests and scores externally produced run results. It does not execute agents or claim that a process is sandboxed.

## Quick start

```bash
cargo run -- validate examples/challenges/hello-rust.json
cargo run -- score examples/challenges/hello-rust.json examples/results/sample-run.json
```

## Challenge contract

A challenge contains an identifier, title, description, time limit, and weighted checks. Each check has a unique ID, category (`correctness`, `security`, or `quality`), positive weight, and visibility (`public` or `hidden`). Keep hidden check definitions outside the agent workspace and never include them in public task context.

A run result records the agent label, elapsed milliseconds, estimated cost in USD, check outcomes, and security findings. Unknown or duplicate check IDs are rejected. Missing outcomes count as failures.

## Score

- Correctness: weighted proportion of passed checks (85%).
- Security: starts at 100 and loses 20 points per recorded finding, floored at zero (10%).
- Efficiency: linear remaining-time score, zero when the time limit is exceeded (5%).

This is a transparent baseline, not a universal measure of agent quality. Calibrate weights before using it for selection or publication.

## Trust boundaries

- The CLI scores results; it does not execute untrusted agent code.
- The caller is responsible for producing trustworthy test results.
- Hidden checks must remain outside the agent workspace, in a separately controlled evaluator.
- Treat agent output, test logs, and challenge text as untrusted input.
- No credentials, private prompts, internal benchmarks, or proprietary project details belong in fixtures.

## Roadmap

1. Challenge schema and deterministic scorecards.
2. Sandboxed execution adapter with resource and network controls.
3. Independent verifier and structured evidence reports.
4. Repeated-run reliability and cost comparisons.
5. Optional Google Cloud deployment after local execution and isolation are proven.
