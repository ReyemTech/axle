# Webhook-first delivery engine: design

Task: `axl-c0523b73` (parent). Plan: [`docs/superpowers/plans/2026-12-15-webhook-first-engine.md`](../plans/2026-12-15-webhook-first-engine.md).

## Problem

Today a GitHub webhook is only a hint (`engine::webhook`, `engine::github::webhook`,
`engine::hints`). Each hint queues the PR (or the PRs at a head, a branch, a merge queue) for
a full GraphQL re-read (`engine::observe`). A busy repository turns every review comment,
check run and push into a full read of the PR: up to 30 commits, 100 checks, 100 reviews,
50 threads, 50 comments and 100 files. When the engine's budget share is spent the lane waits
for GitHub's reset (`budget_capped`), so a webhook that already carried the answer ("check
`ci` passed at head `abc`") waits up to an hour behind it.

## Goal

- A GitHub webhook payload patches the stored PR snapshot directly, with no API read.
- Rules declare which snapshot fields they need. A field that is stale triggers a read; a
  fresh one does not.
- Reads that still happen are prioritised and attributed, and the budget keeps a reserve for
  them.

Non-goals: a second forge; changing what any rule decides on a full read; dropping the
reconcile (it stays the safety net, and the drift counters below say how often it is
needed).

## Snapshot fields

The snapshot (`model::PrSnapshot`) is split into field groups, `SnapField`. A patch, a
freshness stamp and a rule's needs are all expressed in these groups:

| `SnapField` | Snapshot data |
|---|---|
| `State` | `change.state`, `merged_at`, `merge_commit_sha` |
| `Draft` | `change.draft`, `ready_at` |
| `Head` | `change.head_sha`, `source_branch`, `patch_hash`, `files_listed` |
| `Base` | `change.base_sha`, `target_branch`, `default_branch` |
| `Meta` | `change.title`, `body`, `author`, `opened_at`, `updated_at` |
| `MergeMethod` | `change.merge_method` |
| `Commits` | `change.commits`, `commits_complete` |
| `Files` | `change.files`, `files_complete` |
| `Checks` | `checks` (rollup and items) |
| `Mergeability` | `change.mergeable`, `merge_state` |
| `Reviews` | `reviews` |
| `Threads` | `threads` |
| `Conversation` | `conversation` |
| `Queue` | `merge_queue` (entry, position) |
| `QueueRemoval` | `merge_queue`'s last removal (dequeue reason) |
| `Main` | `main` (default branch head and checks) |
| `Stack` | `stack` |
| `Delivery` | `delivery` (releases, deployments) |
| `Landing` | `landing` |

`FieldSet` is a bitset of `SnapField`s with `ALL`, `EMPTY`, set operations, an iterator and
serde (a list of the snake_case words; an unknown word from a newer server is ignored, so a
rollback reads a newer snapshot).

## Snapshot JSON additions

All `#[serde(default)]`, so a snapshot written before them reads as before:

- `fresh: BTreeMap<SnapField, OffsetDateTime>`: the moment each field group is known to be
  at least as new as. A full read sets every field to its `read_started_at` (`read_from()`).
  A patch moves only the fields it wrote. `fresh_at(field)` falls back to `read_from()`,
  which is `taken_at` on a snapshot that has neither, so an old snapshot is fresh everywhere
  at `taken_at`.
- `stale: FieldSet`: fields known to be out of date (an ordering conflict, a patch the
  payload could not fill). A stale field a rule needs makes the rule wait for a read.
- `patches: Vec<AppliedPatch>`: the last 20 patches applied since the last full read, newest
  last: event, delivery id, `received_at`, the payload's `updated_at` and the fields written.
  The Activity view lists them.
- `patched_at: Option<OffsetDateTime>`: when the last patch was applied.

`taken_at` keeps its meaning: when the last full read was taken. The rule pass's
`max_snapshot_age` keeps reading it, so a PR that is only ever patched is still read in full
at least once per reconcile window.

`ChangeRequest.updated_at` (GraphQL `updatedAt`) and `Review.id` (the review's node id) are
read so a patch can be ordered against the stored data and a review event can find its
review.

## Where patches are applied

In the webhook handler, `apply_in_scope` (`src/http/forge.rs`), after the delivery claim
(`claim_webhook_delivery`), so a redelivery never applies a patch twice:

1. The GitHub parser (`engine::github::webhook::parse`) turns the payload into neutral
   `PrFact`s next to today's hints, for example `PrFact::State { number, state, merged_at,
   merge_commit_sha, updated_at }`, `PrFact::Head { number, sha, updated_at }`,
   `PrFact::Check { head_sha, name, state, url }`, `PrFact::Review { number, id, reviewer,
   verdict, head_sha, submitted_at }`, `PrFact::QueueEntered` / `QueueRemoved`. The parser
   never touches the store.
2. For each fact the handler reads the stored snapshot (`pr_snapshot`, which returns its
   `revision`), applies the pure function `patch::apply(&mut PrSnapshot, &PrFact, received_at)
   -> PatchOutcome` (applied fields, fields marked stale, or ignored with a reason), and
   writes back with `replace_pr_snapshot(write, expected_revision)`, a compare-and-swap on
   `pr_snapshots.revision`. On a lost race it reads again and re-applies, up to three times,
   then falls back to today's hint.
3. Hints stay. A fact that cannot be applied (no stored snapshot, a field the payload does
   not carry in full, an ordering conflict) still queues the read it queues today.
4. The projector then writes the patched snapshot to the task's PR rows, as after a read,
   and the rule pass runs for that PR.

### Ordering guard

- **PR-level facts** (state, draft, title, base) compare the payload's `updated_at` with the
  snapshot's `change.updated_at`: newer applies; equal with different values marks the
  fields stale (the forge changed twice within its timestamp resolution); older is ignored.
- **Head-scoped facts** (a check, a review, a commit status, a merge group) apply only when
  they name the snapshot's current `head_sha`; a fact for an older head is ignored, and one
  for an unknown newer head marks `Head` stale.
- **Merged is terminal.** A snapshot in state `merged` is never patched back to open or
  closed, whatever the timestamps say.
- **A full read that started before a patch** must not erase it. The full read's upsert
  bumps `revision`, so the patch's compare-and-swap fails and the patch re-applies on top of
  the newly read snapshot, where the ordering guard keeps whichever is newer. Conversely,
  when the upsert lands after a patch, the observer compares `read_started_at` with each
  `AppliedPatch.received_at` and re-applies the patches received after the read started
  (kept in `patches` until a full read that started after them).

## Rules declare their needs

`Rule::needs(&self) -> FieldSet`, default `FieldSet::ALL`, so an embedder's rule and every
built-in rule behave as today until it declares less. In `decide()` a gate runs before the
rule: when any needed field is in `stale`, or older than the rule's freshness bound, the rule
records a skip ("waiting for a read: checks stale") and the PR is queued for a read with
priority. `auto_merge` keeps `ALL` and acts only on a snapshot whose every field comes from a
full read (no patch since `taken_at`): a merge is never decided on patched data alone.

## Priority, origin and the budget reserve

Each queued read carries a priority (owner request, rule need, webhook hint, reconcile) and
its origin. The budget gains classes: 75 % of the engine's share is reserved for reconcile
and secondary reads (files, releases, stacks), so a burst of webhook-driven reads cannot
starve the safety net, and an owner's **Recheck now** goes first.

Each Activity line names its source: `webhook` (the event, for a patch), `graphql`, `rest`,
`rest 304` (an ETag hit), `reconcile`, `rule` (a read a rule's needs asked for) or `manual`
(an owner request).

## REST ETags

REST reads (files, releases, deployments, the recent-PR list) send `If-None-Match` from an
in-memory LRU of ETags per URL and credential. A `304 Not Modified` does not count against
GitHub's rate limit, so it does not count against the engine's share either; the cached body
is reused. The LRU is in-process, like the event bus, and is lost on restart (the first read
after a start is a normal `200`).

## Drift counters

A table `engine_drift` (scoped, one row per scope, repository, field group and day): how often
a full read found a field different from what patches had left. A field whose drift stays
near zero can be trusted to patches longer; a high count names the event the parser misses.
The Engine page shows it per field.

## Store changes

- `pr_snapshots.revision BIGINT NOT NULL DEFAULT 0` (migration
  `202612150516_pr_snapshots_revision`). Every write bumps it: the full-read upsert (its
  `taken_at` guard unchanged) and `replace_pr_snapshot`.
- `StoredSnapshot.revision`.
- `Store::replace_pr_snapshot(write, expected_revision) -> bool`: one `UPDATE … WHERE …
  revision = expected`, so of two writers that read the same revision exactly one wins. It
  never inserts: a patch needs a stored snapshot.
- Later: `engine_drift` (PR 5 or 6).

## Rollout (6 PRs, stacked)

1. **Groundwork** (no behaviour change): this spec and the plan, `ChangeRequest.updated_at`,
   `Review.id`, `SnapField`/`FieldSet`, the snapshot JSON additions, `pr_snapshots.revision`
   and `replace_pr_snapshot`.
2. **Needs and gate:** `Rule::needs`, the gate in `decide()`, `auto_merge` on full reads only.
   Every rule keeps `ALL` except the ones proven not to need a field.
3. **Priority and source:** work priority and origin, the 75 % reserve, the source on each
   Activity line.
4. **`pull_request` patching:** `PrFact`s for opened, closed, merged, reopened, edited,
   ready/draft, synchronize (head) and base changes; `patch::apply`; the compare-and-swap
   write in `apply_in_scope`; the full read re-applying later patches.
5. **Check, review and merge-group patching:** `check_run`, `check_suite`, `status`,
   `pull_request_review`, `merge_group`; the drift counters.
6. **ETags:** the REST LRU and the `rest 304` source.

Each PR is behind no flag: PR 1 changes nothing, PRs 2 and 3 change scheduling only, and PRs
4 to 6 keep every hint, so a wrong patch is corrected by the next read.

## Risks

- A patch that applies a wrong value is visible until the next full read. Mitigation: hints
  stay, `auto_merge` needs a full read, and the drift counters measure it.
- `updated_at` has one-second resolution on GitHub; two changes in one second are marked
  stale rather than guessed.
- Snapshot JSON grows by the `fresh` map (19 timestamps) and up to 20 patch records.
