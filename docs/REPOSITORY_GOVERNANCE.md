# Repository governance

## Main branch policy

The intended protection policy for `main` is:

- Changes enter through pull requests.
- Require the `Verify Rust starter` status check and require it to be up to date with the base branch.
- Require conversation resolution.
- Dismiss stale approvals when the diff changes.
- Do not require a second person's approval while this remains a solo-maintained repository.
- Enforce the rules for administrators.
- Block force pushes and branch deletion.
- Do not require code-owner approval by itself; the owner is the only listed code owner.

GitHub branch protection is repository configuration, not a file-level setting. The repository connector currently cannot write branch-protection settings, so this policy is provided as an explicit owner-run script rather than claiming it has been enabled.

## Apply the policy

From an authenticated terminal with GitHub CLI access and repository administration permission:

```bash
bash scripts/configure-branch-protection.sh
```

The script configures the policy and reads it back for confirmation. It does not change repository contents. If GitHub rejects a setting due to account or plan limitations, inspect the error and configure the equivalent ruleset in Settings → Rules → Rulesets.

## Branch hygiene

Before deleting any non-main branch, compare it against `main` and inspect every ahead commit and changed file. Branches that diverge from main are not automatically safe to delete: they may contain changes that were never merged. Keep them until their contents have been reconciled.
