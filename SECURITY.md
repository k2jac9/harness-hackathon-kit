# Security Policy

## Project status

Harness Arena's Podman + gVisor execution backend is experimental. CI validates the Rust code, mocked lifecycle behaviour, and CLI smoke paths; it does not attest that a particular host kernel, Podman build, gVisor runtime, seccomp profile, or storage configuration provides the required isolation. Do not expose this backend to untrusted workloads or treat it as production-safe until the compatible-host integration gates and an independent security review have passed.

## Reporting a vulnerability

Please use GitHub's private vulnerability reporting or create a private security advisory for this repository. Do not publish exploit details, credentials, private workload data, or unpatched vulnerability information in a public issue.

Include the affected commit or release, operating system and kernel, Podman and gVisor versions, relevant configuration with secrets removed, reproduction steps, and the impact you observed. Do not include live credentials, environment values, private artifacts, or customer data.

## Scope and disclosure

Security reports about the runner, registry, recovery path, artifact staging, process supervision, and sandbox configuration are in scope. Reports about unsupported host configurations should still include enough detail to distinguish a host limitation from an application defect.

We will assess reports and coordinate a fix and disclosure where appropriate. No response or remediation-time guarantee is implied by this policy.
