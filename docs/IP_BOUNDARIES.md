# Intellectual Property and Disclosure Boundaries

This project is a clean-room competition template. It must remain independent of private research and production systems.

## Safe public material
- Generic engineering conventions and task templates
- Common testing and CI patterns
- Public documentation and standard tool configuration
- Original demo code written specifically for the competition
- Synthetic data created for the demo

## Do not copy into this repository
- Private prompts, skills, hooks, agent policies, or orchestration graphs
- Proprietary runtime, memory, routing, verification, or settlement algorithms
- Internal benchmarks, unpublished research, private datasets, or customer data
- Credentials, tokens, private endpoints, local paths, or infrastructure state
- Source code or configuration from private repositories
- Raw agent transcripts containing any of the above

## Separate the environments
Use a fresh clone, dedicated working directory, and separate agent session. Do not mount private project directories into the competition environment. Do not reuse production credentials. Keep the competition repository's dependency graph explicit.

## Publication and event terms
Before participating, read the event rules and ask organizers:
1. Who owns code created during the event?
2. What license or reuse rights are required for submitted code?
3. Can organizers publish or redistribute harness files and agent configurations?
4. Are sanitized or curated chat logs accepted?
5. What retention and access rules apply to submitted logs?

A public GitHub repository can be copied and inspected. Do not rely on obscurity as an IP protection measure. Do not submit material unless you are comfortable with the rights and publication terms.

## Log handling
Prefer not to collect transcripts unless required. If logs are required, use a dedicated session with no private context, inspect the full logs manually, and remove secrets and unrelated personal data before submission. Automated redaction is not proof that a log is safe.

## Incident response
If private material is accidentally exposed:
1. Stop publishing immediately.
2. Revoke exposed credentials and rotate affected secrets.
3. Remove the material and assess repository history, forks, caches, and artifacts.
4. Notify affected owners where appropriate.
5. Do not assume deleting the latest file removes earlier public copies.
