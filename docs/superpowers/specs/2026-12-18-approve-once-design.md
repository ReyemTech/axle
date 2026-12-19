# Approve once: an owner approval that survives small in-scope pushes

## Problem

Auto-merge's gate 6 leaves every high-risk pull request to the owner ("PR #n is high risk:
…"). The owner merges it by hand, and every PR above it in a stack waits. After each
restack or small follow-up push the owner is asked the same question again, about the same
change. Axle has no stored approval today: plan approval is never reset, GitHub reviews are
read but never required, and **Merge PR** is a one-off act.

## Design (option A of the plan)

The owner approves a high-risk PR once. Auto-merge keeps the approval while later pushes
stay inside what was approved and grow little; otherwise it asks again and says what
changed. Every other gate (a clean review round on the head, CI, main, merge state) still
applies.

### The approval mark

- An engine mark, rule `owner_approval`, head `any`, one per PR. No migration: marks are
  keyed by PR, head and rule, with a JSON detail, and a new rule name needs no column. It
  sits beside the pause mark (rule `auto_merge`) without touching it.
- Approve writes `{"approved": true, "at": <RFC 3339>, "scope": <Scope>}`; withdraw writes
  `{"approved": false, "at": …}`. Each write replaces the whole detail, so a withdrawal leaves
  no scope behind. The latest mark wins (`approval::approval_of`).
- `Scope` = the approved head, each changed file with its additions and deletions, whether
  the file list was complete, the task's declared paths copied at approval, and the total
  changed lines. Declared paths are copied, so an agent editing `paths` later cannot widen
  what the owner approved.
- `DeliveryService::set_merge_approval(task, key, approved)` writes it, plus a quiet note
  in the task's thread. Approving is refused unless the PR's newest `auto_merge` decision,
  on its current head, is gate 6 asking the owner (high risk, or a lapsed approval).
  A PR whose changed-file list is incomplete cannot be approved (it would lapse at once).
  Withdrawing is always allowed. Declared paths come from the task's newest
  `paths_declared` event: a delivering task's declared reservations are no longer live. Only the owner's UI calls it: no MCP tool, no `/v1` route.

### The scope rule (`approval::judge`, pure)

`judge(scope, files_now, files_complete, max_growth)` is `Kept { follow_up }` or
`Lapsed { outside, incomplete, lines_then, lines_now }`:

- **In scope:** each changed path, and a rename's old path too, is an approved file or matches
  an approved glob (the same glob rules as risk tiers: a literal path covers its subtree).
- **Growth:** changed lines now minus approved lines may be at most
  `delivery.approval_max_growth` percent of the approved lines (default 25), or 20 lines,
  whichever is more. Shrinking is always fine.
- **Incomplete:** a file list cut short, now or at approval, always lapses.
- `follow_up` is true when the files or their counts differ from the approved ones (a
  follow-up push rather than the approved state or a pure restack of it).

### Gate 6 (step 2/3)

On a high-risk verdict, the newest approval decides: `Kept` passes the gate ("high risk,
approved by the owner at <head>", or "approved, small follow-up push (+N lines)");
`Lapsed` fails it with "PR #n changed since your approval: …", naming at most `HIGH_SHOWN`
outside paths and the line counts; no approval keeps today's reason. Shadow mode reports
the same words and sends nothing. A merge clears nothing: the mark dies with the PR.

### UI and docs (step 3/3)

**Approve merge** / **Withdraw approval** on the task page beside Pause (CSRF POST, owner
only, shown when gate 6 is the reason), chips with text, the board tag
`Ready to merge · high risk · approved` / `· approval needed again`, and the docs.

## Rollout and safety

- Mixed pods are safe: an old pod does not read the mark and treats the PR as high risk.
- `delivery.approval_max_growth` ships in step 1 as stored, not enforced; step 2 enforces it.
- Known limits: growth is net changed lines (churn that nets to zero passes), and a rewrite
  inside scope and under the threshold keeps the approval, bounded by the clean review round
  gate 4 still requires. Required GitHub approvals in branch protection still block the
  merge; Axle neither gives them nor reads them.

## Out of scope

Plan approval, approving on GitHub, branch protection, the Codex carry-forward (exact patch
hash), hunk-level scope, and approval of low-risk PRs or of **Merge PR**.
