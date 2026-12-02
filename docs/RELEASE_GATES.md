# Release and deployment gates

## Current status

Harness Arena is a clean-room, public starter. The Podman + gVisor backend is an **experimental local backend** behind an explicit opt-in. Its durable execution registry is SQLite on the local host, and artifact staging is local filesystem storage.

A green GitHub Actions run proves that the checked-in Rust verification suite passes on the hosted runner. It does not prove that the host kernel, rootless Podman configuration, gVisor runtime, seccomp policy, cgroup limits, or storage permissions enforce the intended boundary. Do not run untrusted workloads or describe this backend as production-safe until all gates below are complete.

## Gate 1: repository verification

Required for every change:

1. Run `bash scripts/verify.sh`.
2. Require the GitHub Actions check named `Verify Rust starter` to pass.
3. Review changes to `src/`, `.github/workflows/`, `SECURITY.md`, and this document for accidental disclosure and changed trust boundaries.
4. Keep public fixtures synthetic. Follow [IP boundaries](IP_BOUNDARIES.md).

## Gate 2: compatible-host runtime validation

Run `scripts/integration-podman-runsc.sh` on a disposable, supported Linux host with:

- rootless Podman and cgroup v2;
- subordinate UID/GID mappings;
- the intended gVisor `runsc` build;
- a reviewed, deny-by-default, non-symlink seccomp profile;
- a pre-pulled OCI image pinned by digest and containing `/bin/true`.

Record the kernel, distribution, Podman version, runsc version, seccomp profile SHA-256, image digest, and the complete redacted preflight/integration output.

The current integration script is only a positive smoke test. Before any untrusted-workload pilot, add and pass adversarial tests for:

- denied outbound networking, including DNS and access to host or cloud metadata endpoints;
- read-only root filesystem, read-only artifact mounts, non-root UID, dropped capabilities, and no-new-privileges;
- effective CPU, memory, and PID limits observed from the kernel, including limit-exhaustion events;
- wall-time termination, output floods, fork/process storms, and background descendants retaining host pipes;
- interrupted Podman clients, orphaned containers, name replacement, PID reuse, and repeated recovery;
- artifact symlink traversal, concurrent source mutation, staging cleanup failure, and retry behavior.

Any unresolved cleanup or identity ambiguity must remain visibly unresolved. Never convert an uncertain state into success.

## Gate 3: independent security review

Before a production or public multi-tenant launch, obtain an independent review of:

- the threat model and host/container trust boundary;
- Podman and gVisor configuration and version support;
- seccomp policy semantics, user namespaces, cgroups, and network enforcement;
- artifact staging, path handling, process supervision, and crash recovery;
- tenant separation, evidence integrity, logging, and secret handling.

Track findings to closure and rerun the relevant adversarial tests. A positive `/bin/true` smoke test is not a security audit.

## Gate 4: Google Cloud deployment

Do not expose the current local backend as a multi-host service. SQLite WAL and local staging are not a distributed coordination or artifact-storage layer.

The proposed Google Cloud architecture should keep control and execution planes separate:

- **Control plane:** a small authenticated Cloud Run API for challenge metadata, run submission, status, and reviewer actions. It must never execute arbitrary workload code in the API process.
- **Coordination:** migrate the registry contract to Cloud SQL for PostgreSQL before multiple workers or replicas are introduced. Use transactional claims, expiring leases, idempotency keys, and an auditable state-transition log.
- **Artifacts and evidence:** use Cloud Storage for content-addressed, digest-verified artifacts and immutable evidence references. Enable recovery protections deliberately; Object Versioning retains prior object generations, while soft delete and retention controls address different deletion risks. Do not assume versioning protects against bucket deletion.
- **Execution plane:** keep untrusted execution in a separately managed sandbox tier. GKE Sandbox provides gVisor or microVM-based isolation options for untrusted Pods. Cloud Run sandboxes are another possible option, but the Cloud Run documentation currently marks them Preview; evaluate their isolation, shared resource limits, egress policy, and operational constraints before relying on them for production.
- **Queueing and identity:** use a durable queue with idempotent consumers and narrowly scoped service identities. The workload must not receive control-plane credentials, service-account tokens, metadata access, or secrets through environment variables or mounted paths.
- **Image supply chain:** use immutable image digests, an allowlisted registry, vulnerability scanning, and signed build provenance. Workload egress stays denied by default.

Implement a separate cloud execution adapter behind the existing backend contract. Do not silently turn the local Podman adapter into a remote or privileged control-plane service.

Official platform references:
- [GKE Sandbox](https://docs.cloud.google.com/kubernetes-engine/docs/concepts/sandbox-pods)
- [Cloud Run code execution and sandboxes](https://docs.cloud.google.com/run/docs/code-execution)
- [Cloud Run container security contract](https://docs.cloud.google.com/run/docs/container-contract)
- [Cloud Storage Object Versioning](https://docs.cloud.google.com/storage/docs/object-versioning)

## Repository governance

The `.github/CODEOWNERS` and pull request template establish review expectations, but they do not protect `main` by themselves.

Configure a GitHub ruleset or branch protection rule for `main` with:

- require pull requests before merging;
- require the `Verify Rust starter` status check;
- require conversation resolution;
- block force pushes and branch deletion.

For this solo-maintained repository, do not require an approval from a different person until a second maintainer is available, because the PR author cannot approve their own PR. Once a second maintainer exists, add code-owner review and dismiss stale approvals after new commits.
