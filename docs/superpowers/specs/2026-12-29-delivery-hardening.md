# Delivery hardening design

## Goal

Bound autonomous PR follow-up and task retry behavior, keep fix prompts safe around untrusted review and check text, make task claims report repository freshness when possible, and limit agent-created task nesting.

## Behavior

- Follow-up automation skips draft PRs, allows at most three CI/conflict fix rounds and ten review-comment-only wakes, and stops after three days without activity. A verified human commit on the PR branch pauses new dispatches and notifies the owner. Already-claimed work stops at its next safe boundary without reset or stash; the pause remains until owner resume.
- CI and review text is framed as untrusted input. Prompts account for LEFT-side and outdated comments, prohibit `git reset --hard` and stash, require `git diff --check` and focused tests, and include at most 150 trailing lines from each of at most five broken checks.
- A re-claim chain parks after three failed-start or lost-lease attempts. Agent-authored `failed` results do not count. Store writes from superseded leases, including stale writers in the same session, are rejected; valid renewal and lease-free transitions continue to work.
- `task_claim` includes a best-effort snapshot against the default base or stacked-PR base, with behind count and recent subjects when available. It warns when more than 20 commits behind and succeeds when repository data is unavailable.
- Agent-created child tasks have a default nesting cap of four. Only the owner may raise it. The check runs under insertion/promotion guards; harness subagent delegation is outside this limit.

## Approach

Use existing delivery policy/state and task history where possible. Put race-sensitive task rules in the store guard and cover both backends with store-matrix tests. Keep repository snapshots best-effort at claim time so missing local or remote data cannot prevent a claim. Preserve fail-open harness hooks.

## Validation

The acceptance checks are `delivery-followup-caps-prompts` (`cargo test --test delivery engine_followups_`), `retry-chain-breaker-stale-lease` (`cargo test --test store_work store_tasks_`), `claim-stale-base-best-effort` (`cargo test --test server mcp_tools_claim_`), and `task-delegation-depth-limit` (`cargo test --test store_work store_delegations_`). Run formatting, relevant SQLite/Postgres matrix tests, relevant Clippy, and `axl check`; do not run the full suite.
