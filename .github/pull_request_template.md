## Summary
<!-- What changed and why? -->

## Verification
- [ ] `bash scripts/verify.sh` passes locally, or the reason it could not be run is stated.
- [ ] The CI check "Verify Rust starter" passes.
- [ ] Tests cover changed behavior and relevant failure paths.
- [ ] Documentation and examples match the implemented behavior.

## Clean-room and IP boundary
- [ ] No private prompts, skills, hooks, policies, orchestration graphs, or proprietary source code were copied here.
- [ ] No internal benchmarks, private datasets, customer data, raw transcripts, credentials, tokens, or private endpoints are included.
- [ ] New fixtures and demo data are synthetic or explicitly licensed for publication.
- [ ] Any event or third-party code license obligations have been reviewed.

## Runtime / security changes
<!-- Complete this section when changing execution, recovery, storage, or sandbox code. -->
- [ ] Trust boundaries and failure behavior are documented.
- [ ] Resource limits, timeout, cancellation, and cleanup paths are tested.
- [ ] No production-isolation claim is made from unit tests or ordinary CI alone.
- [ ] Compatible-host integration evidence is attached or the remaining integration gate is explicitly recorded.
