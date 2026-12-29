# Wake Claim Capacity and Child-Backed Parent Completion

## Problem

A session's build cap currently treats every live claimed lease as active build work, including coordinator parents whose implementation is already in child tasks or PRs. That can make a session appear over capacity when it has no builder running. Separately, a coordinator parent may have all implementation and spec evidence on its child tasks, but explicit completion asks for a parent push and can require a meaningless no-op branch.

## Chosen behavior

### Session build cap

A claimed task with at least one unfinished direct child is a coordinator parent. It does not count toward the build cap when it has neither an active delegation nor a push strictly newer than the server-side cutoff `now - 15 minutes`. A push at the cutoff is idle. A leaf task continues to count even if it has no recent activity. Existing offered-task parent and grandparent exceptions remain. The same policy must inform the guarded reservation, router skip explanation, and autonomy candidate selection. The guarded store statement remains authoritative and atomic.

### Parent completion

A parent with approved specs may complete without its own pushed head only when its direct child work is closed, at least one child is done, and each approved parent spec has clean evidence at a done child's authoritative current pushed head. Cancelled children do not supply evidence. A child result must match the parent spec identity and command, be clean, non-empty, and current for the pushed head. Missing, stale, dirty, failed, timed-out, xpass, or empty-selection evidence blocks completion. Existing parent-push completion takes precedence. Leaf completion, authorization, guardrails, and automatic parent completion keep their current rules. Never synthesize a parent push.

The service may collect child candidates, but the store transaction must recheck child membership, closure, pushed heads, and latest check-event identities before recording completion in SQLite and PostgreSQL. A concurrent child update makes the completion fail and require fresh evidence. The completion event identifies the source child and head.

## Boundaries

- No changes to machine-load, project, delegation, or subagent capacity gates.
- No remote branch operations.
- No bypass for stale lease or authorization rules.
- No automatic completion policy change.
- Preserve the hook's `expect = "fail"` acceptance checks only until they pass.

## Acceptance

1. An idle coordinator parent does not consume capacity; an active delegation or push within 15 minutes keeps it counted; idle leaf tasks remain counted; cutoff and existing ancestor exceptions are exact.
2. Router explanation, autonomy selection, and atomic reservation agree on the count in SQLite and PostgreSQL.
3. Parent completion accepts only current, closed-child, clean evidence for every approved spec; it rejects stale or invalid evidence and rechecks against races in the completion transaction.
4. Existing parent-push, leaf, auto-completion, authorization, guardrail, and lease-free behavior remains intact.
