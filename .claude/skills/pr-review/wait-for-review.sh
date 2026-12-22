#!/usr/bin/env bash
# Waits up to 35 minutes for Claude's review of a pull request's latest commit:
# the "Claude Code Review" workflow run at the local HEAD, which must be pushed.
# Exits 0 once that run succeeded, 1 if no run started or it never finished,
# 2 if GitHub could not be asked, 3 if the run itself failed.
set -euo pipefail
N=$1
WORKFLOW=claude-code-review.yml
gh_failed() {
  echo "gh failed; this is not a missing review" >&2
  exit 2
}
HEAD=$(git rev-parse HEAD)
for poll in $(seq 35); do
  # A cancelled run is one the workflow's concurrency group replaced: skip it.
  run=$(gh run list --workflow "$WORKFLOW" --commit "$HEAD" --event pull_request --limit 10 \
    --json databaseId,status,conclusion,headSha \
    --jq '[.[] | select(.conclusion != "cancelled")][0] // empty | "\(.databaseId) \(.status) \(.conclusion) \(.headSha)"') || gh_failed
  if [ -z "$run" ]; then
    # A run registers within seconds of the push. None by the
    # third poll means none is coming: a draft, or a branch the workflow skips.
    if [ "$poll" -ge 3 ]; then
      remote=$(gh pr view "$N" --json headRefOid -q .headRefOid) || gh_failed
      if [ "$remote" != "$HEAD" ]; then
        echo "Pull request $N is at $remote, not the local $HEAD: push or pull first"
      else
        echo "No Claude review run started for pull request $N at $HEAD"
      fi
      exit 1
    fi
  else
    read -r id status conclusion sha <<<"$run"
    if [ "$status" = completed ]; then
      if [ "$conclusion" = success ]; then
        echo "Claude reviewed $sha (run $id)"
        exit 0
      fi
      echo "Claude review run $id ended $conclusion: gh run view $id --log-failed"
      exit 3
    fi
  fi
  sleep 60
done
echo "Claude review run for pull request $N did not finish in 35 minutes"
exit 1
