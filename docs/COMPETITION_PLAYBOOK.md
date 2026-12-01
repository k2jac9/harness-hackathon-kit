# Competition Playbook

## Before the event
- [ ] Read the official rules, submission requirements, judging criteria, and IP terms.
- [ ] Confirm whether source code, prompts, agent configuration, and chat logs must be public.
- [ ] Ask whether sanitized logs are accepted and what organizers may publish or reuse.
- [ ] Use a dedicated GitHub repository, account/session, and isolated workspace.
- [ ] Confirm the repository contains no private dependencies, secrets, datasets, or internal implementation details.
- [ ] Install the required toolchain and run `bash scripts/verify.sh`.
- [ ] Prepare a short demo path and a fallback recording or screenshots if permitted.

## At kickoff
1. Capture the exact specification and submission deadline.
2. Identify hidden-test assumptions and explicit constraints.
3. Create a task brief and turn requirements into acceptance criteria.
4. Establish a working baseline before adding complexity.
5. Assign one person to track requirements, time, and submission compliance.

## During implementation
- Work in small commits.
- Keep the build green.
- Add a test for each requirement and regression.
- Use least-privilege credentials and avoid unnecessary integrations.
- Do not paste secrets, private code, or proprietary prompts into agent sessions.
- Re-check the diff and generated files after agent changes.
- Preserve time for integration, documentation, and the final submission.

## Before publishing
- [ ] Inspect `git status --short` and `git diff --stat`.
- [ ] Inspect the complete diff, including hidden files and generated artifacts.
- [ ] Search for tokens, passwords, private URLs, personal data, and internal names.
- [ ] Confirm no raw chat logs or agent traces are included unless explicitly required.
- [ ] Run the full verification script from a clean checkout.
- [ ] Verify the public repository URL and submission form.
- [ ] Confirm license and attribution requirements.

## Final 30 minutes
Freeze scope. Fix only submission-blocking defects. Run tests, verify the demo, check links, and submit early enough to recover from upload or platform failures.

## After the event
Preserve the public submission and evidence. Remove temporary credentials and revoke tokens that were created for the event. Record lessons learned separately from proprietary research.
