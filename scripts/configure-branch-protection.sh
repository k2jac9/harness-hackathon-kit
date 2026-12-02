#!/usr/bin/env bash
set -euo pipefail

REPOSITORY="${GITHUB_REPOSITORY:-k2jac9/harness-hackathon-kit}"
BRANCH="main"

command -v gh >/dev/null 2>&1 || {
  echo "error: GitHub CLI (gh) is required." >&2
  exit 1
}
gh auth status >/dev/null

echo "Applying required PR, CI, and conversation-resolution rules to ${REPOSITORY}:${BRANCH}"
gh api --method PUT "repos/${REPOSITORY}/branches/${BRANCH}/protection" \
  --input - <<'JSON'
{
  "required_status_checks": {
    "strict": true,
    "contexts": ["Verify Rust starter"]
  },
  "enforce_admins": true,
  "required_pull_request_reviews": {
    "dismiss_stale_reviews": true,
    "require_code_owner_reviews": false,
    "required_approving_review_count": 0
  },
  "restrictions": null,
  "required_conversation_resolution": {
    "enabled": true
  },
  "allow_force_pushes": false,
  "allow_deletions": false
}
JSON

echo "Branch protection configured. Verify it in GitHub repository settings."
gh api "repos/${REPOSITORY}/branches/${BRANCH}/protection" \
  --jq '{required_status_checks, required_pull_request_reviews, required_conversation_resolution, enforce_admins, allow_force_pushes, allow_deletions}'
