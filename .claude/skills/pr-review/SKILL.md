---
name: pr-review
description: Claude's review on a pull request — waiting for it, fixing or declining each finding, answering and resolving every thread, then checking the pull request merges cleanly onto main. Use straight after `gh pr create`.
---

# Working Claude's review

`.github/workflows/claude-code-review.yml` has Claude review a pull request
when it opens, then review each later push: only what the push changed, for at
most three rounds. Claude only ever comments — it never approves — so the pull
request is ready for the maintainer when it merges cleanly onto `main`, its
checks are green, every review thread is resolved and the closing comment is
posted. Never merge, never enable auto-merge.

A green review check means Claude reviewed that exact commit and posted a
summary. Red means it did not. Never call an unreviewed commit reviewed, and
never read silence as a pass.

Work a whole round before pushing: fix every finding, then push once, because
each push spends a round. After round three, stop: if Claude is still finding
real defects, the approach is the problem, so say that to the maintainer. Never
close and reopen the pull request to get more rounds; that is the maintainer's
call.

## 1. Wait for the review

The review is a workflow run on the pull request's latest commit. The wait is a
script, because a session's permission check refuses the same loop typed
inline. Run it in the background, never behind a foreground sleep:

```bash
.claude/skills/pr-review/wait-for-review.sh <pr number>
```

Shell variables do not outlive a call, so each command below sets its own `N`
and `REPO`.

Exit 2 means `gh` itself failed (auth, rate limit, network), not that the
review is missing: read the error, fix it and run the script again.

Exit 3 means the run failed. Read why with the command the script prints,
re-run it once (`gh run rerun <run id> --failed`) and run the script again.
Exit 1 means no run started, or it did not finish in 35 minutes. On exit 1, or
a second exit 3: post a pull request comment saying which commit Claude did not
review and why, tell the maintainer, stop. Two failures are expected, so do not
re-run them: the round limit, and a pull request that edits
`claude-code-review.yml`, which the action refuses to review. For that one, run
`/code-review high` locally, work its findings, and say in the closing comment
that the review was local. A run that ended `skipped` was never going to review: the pull request is a
draft, or comes from a fork or Dependabot, which GitHub runs without the secret.
A run that fails on authentication or a usage limit is the maintainer's to fix.

## 2. Read it

Claude posts each finding as an inline comment, which is a review thread. Threads
from a person or another review bot are worked the same way. Every round also
posts one summary comment: the number of findings, the risk tier, and what Claude
could not check.

- The unresolved threads:

```bash
N=<pr number>; REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner)
gh api graphql -f query='query($owner:String!,$name:String!,$n:Int!){repository(owner:$owner,name:$name){pullRequest(number:$n){reviewThreads(first:100){nodes{id isResolved path line comments(first:20){nodes{databaseId author{login} body}}}}}}}' \
  -f owner=${REPO%/*} -f name=${REPO#*/} -F n=$N \
  --jq '.data.repository.pullRequest.reviewThreads.nodes[] | select(.isResolved | not)'
```

- The summaries, whole — never grep them, never `head` them:

```bash
N=<pr number>; REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner)
gh api "repos/$REPO/issues/$N/comments?per_page=100" \
  --jq '.[] | select(.user.login == "github-actions[bot]" and (.body | contains("<!-- claude-review sha="))) | .body'
```

  A summary that names files Claude did not read, or something it could not
  check, is unfinished review: check it yourself and say so in the closing
  comment.

## 3. Fix or decline each finding

Claude's review is an opinion, not a verdict. It reads the diff, the pull
request's description and `CLAUDE.md`, but not the conversation or the decisions
behind the work, so it will flag deliberate choices as mistakes and miss what the
pull request was for. You have that context; weigh each finding against it and
the code, and act only on what survives. The bias runs the other way too: you
just wrote this code, and a finding that stings is not wrong for stinging.
Decline for a reason you can state, never to defend the work.

Fix a real defect, or a breach of `CLAUDE.md` or `.claude/rules/`.
Decline when the finding:

- contradicts a decision agreed for this work, or stated in the pull request
  description — say which and why;
- asks for style the house rules don't hold, or work outside the pull
  request's scope;
- would change what the product does beyond what was agreed. That is a new
  decision, not a review fix: reply "Left for the maintainer: <why>" and name it
  in the closing comment.

This repository is public, and so is every reply. If a finding or a summary points
at a security hole that is already in `main`, tell the maintainer privately and
describe it nowhere on the pull request.

## 4. Commit the fixes

Run the gate as for any commit — `make check` green when the fix touches code,
the manifests or `deny.toml`. When a finding is one case of a wider mistake, fix
every case. Then commit with a Conventional Commits message, staging files by
name. Do not push yet: a push starts the next round, which reads the threads as
they are at that moment. New commits only; the one force push this skill allows is
the rebase in step 6.

`main` merges by squash, so the pull request title becomes the commit
release-please reads. If a fix changes what the pull request does, update the
title to match; the `Validate PR title` check holds it to a lowercase
Conventional Commits subject.

## 5. Answer and resolve every thread, then push

Reply to the thread's first comment, then resolve it — one call per thread,
never a shell loop over them, which the permission check refuses:

```bash
N=<pr number>; REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner)
gh api repos/$REPO/pulls/$N/comments/<databaseId>/replies \
  -f body='Fixed in <sha>: <what changed>.'   # or 'Not changing: <reason>.'
gh api graphql -f query='mutation($id:ID!){resolveReviewThread(input:{threadId:$id}){thread{isResolved}}}' -f id=<thread id>
```

A summary has no thread: answer it in the closing comment.

Then push, once, and go back to step 1: Claude reviews the fixes. With nothing to
push, go on.

## 6. Check it merges

`main` merges by squash, so a branch that is only behind needs nothing more. A
conflict does:

```bash
N=<pr number>
gh pr view $N --json mergeable,mergeStateStatus   # UNKNOWN means GitHub is still computing: ask again
```

On `CONFLICTING`, `git fetch origin`, rebase onto `origin/main`, resolve the
conflicts and run `make check`, then push with `git push --force-with-lease` —
never a bare `--force`. That push spends a round, and Claude reviews the whole
pull request again, so go back to step 1. Stop and tell the maintainer which files
conflict if a conflict cannot be resolved without choosing between two behaviours,
if no round is left, or if the push is refused.

Wait for the checks to finish on the head (`gh pr checks $N --watch`). On a
fresh head the watch can return at once — "no checks reported", or pending
checks it did not wait for — because the checks have not registered yet. Do
not read that as done: run it again, or poll
`gh pr view $N --json mergeStateStatus` until it leaves `UNKNOWN` and
`UNSTABLE` (checks still pending). A red check is yours to fix as in step 4,
except a `review` check that is red for one of the two expected reasons in step 1.
That one stays red, and the state stays `UNSTABLE`: stop polling once every other
check is green. `Advisories` can also be red for a dependency the pull request did
not change: leave it, and say so in the closing comment.

## 7. Close

Confirm no thread is unresolved (the step 2 query returns nothing) and
`gh pr view $N --json mergeStateStatus` reads `CLEAN` (or
`UNSTABLE` only because of an expected red `review` or `Advisories`), then post
one pull request comment:

```
Claude review: <n> rounds, last reviewed <sha>, <low|medium|high> risk
Fixed: <finding> (<sha>) …
Declined: <finding> — <reason> …
Left for the maintainer: <finding> — <why> …
```

Name any commit Claude did not review, and why. Omit an empty heading; with no
findings at all, say so in one line. If you think the risk tier is wrong, say
which it should be and why. On high risk, name the files the maintainer
should read. Then stop.
