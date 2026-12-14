# Delivery follow-up rate

Delivery metrics 1/4 (Axle task `axl-c47af62f`, under the parent task "Metrics: reverts
and fix-forwards per 1,000 merges"). It extends [Process metrics](2026-12-09-process-metrics-design.md)
with a **Delivery health** section: how many merges were reverted or fixed forward within
a week, per 1,000 merges. User-facing definitions are in `docs/process-metrics.md`; this
document records how the facts are collected and why.

## Goal

Report, per project or for all projects and over the selected 7, 30 or 90 days, the share
of merges into the default branch that needed a follow-up: a revert, or a fix that touched
the same files. Every merged pull request the delivery engine observes counts, whether a
task holds it or not, so the rate reflects the repository, not only Axle-tracked work.

## Definitions

The rules are pure functions in `src/delivery/followups.rs`, used by the engine's writer,
both stores and the metrics service.

- A **merge** is a PR merged into its repository's default branch. A release PR (source
  branch `release-plz-*`) is stored but is neither a merge nor followed up.
- A **revert** has a title starting `Revert "` or matching `^revert(\(.+\))?!?:`, or a body
  holding `This reverts commit <sha>` (at least 7 hex characters) or
  `Reverts <owner>/<repo>#N` for the same repository. It follows up the merge whose merge
  commit matches `<sha>` (prefix match either way) or whose number is `N`.
- A **fix-forward** is a non-revert whose title starts with `fix` in any case and that
  shares at least one counted file with an earlier merge in the same repository. It
  follows up only the most recent such merge. Lockfiles and `CHANGELOG.md` are not counted
  (`IGNORED_FILES`), since almost every change touches them.
- Either counts only when merged within `FOLLOWUP_WINDOW` (7 days, inclusive) after the
  merge it follows up. Merges are ordered by `(merged_at, number)`, so two merges in the
  same second still have one order.
- The **rate** is distinct followed-up merges per 1,000 merges in the period. A merge both
  reverted and fixed forward counts once in the rate and once in each part. Follow-ups are
  dated by the merge they follow up, so the last 7 days are provisional.

## Facts

Migration `202612132230_delivery_merges.sql` (same name for SQLite and Postgres) adds two
scoped tables:

- `delivery_merges`, keyed `(scope_id, repo, number)`: title, merge SHA, `merged_at`,
  `merged_by_kind` (`ui` from the task page, `auto` from Axle's auto-merge, `forge` for
  anyone else), `is_release`, the revert marks (`is_revert`, `reverts_sha`,
  `reverts_number`), the stored follow-up (`followup_of_number`, `followup_kind`),
  `project_id` and `observed_at`.
- `delivery_merge_files`, keyed `(scope_id, repo, number, path)`: each merge's counted
  files, with the merge time, indexed by `(scope_id, repo, path, merged_at)` for the
  overlap lookup.

Both carry `scope_id NOT NULL` with the scope triggers on SQLite, forced row-level
security, the `axl_scope` policy and `scope_id`-leading indexes on Postgres. They are in
`PURGE_ORDER`, the archive export and the project-merge remap. `project_id` has no foreign
key: a fact outlives a project merge's remap.

## Writer and attribution

`delivery::engine::merges::record` runs in `Observer::upsert` for every stored snapshot
that is merged into its default branch, before the snapshot itself is written. A failed
record fails the write, so the retry records it again instead of storing the snapshot
alone. It calls `Store::record_delivery_merge`, which in one transaction:

1. Ignores a write whose `observed_at` is older than the stored one, as
   `upsert_pr_snapshot` does with an older snapshot. A backfilled row (`observed_at` NULL)
   never blocks a write.
2. Merges the write into the stored row (`store::delivery_merges::merged_row`): a known
   merger (`ui`, `auto`) is kept over `forge`; Axle's own records (an `auto_merged` or
   `merged_from_ui` event, a live auto-merge or pending task-page merge) supply the merger
   when the forge does not; an empty file list keeps the stored files.
3. Replaces the revert marks only when the write read the description (`body_read`). A
   write without a body (a backfill, a source that does not carry it) keeps the stored
   marks; an edited description that drops a revert line clears them.
4. Looks up the project: the task holding the PR, else the project whose delivery or
   forge repository it is. A later write after a task links the PR moves it to the task's
   project, and the metrics read matches the task's project at read time too.
5. Relinks every merge of the repository that may credit this one
   (`followups::relink`): the merges in `[merged_at - 7d, merged_at + 7d]` are loaded and
   those at or after this merge are linked again. A write that changes nothing returns
   early.

Fix-forward overlap matches a renamed file's old path as well as its new one
(`project::files_of` lists both), so a fix that renames `a.rs` to `b.rs` follows up a merge
that touched `a.rs`. Up to `MAX_PR_FILES` (300) paths are kept per PR, a rename's two
paths never split.

## Observation completeness

The GraphQL PR query returns the first 100 files, without old paths. A merged PR lists its
files over REST (`GET /pulls/{n}/files`, which gives `previous_filename`) when:

- the GraphQL page is cut (`totalCount` above the page), or
- any file's `changeType` is `RENAMED` or `COPIED`,

and the recorded head holds no list yet. A list read when the PR was open (every open PR
reads its files for the patch hash) is carried at the same head, so most merges need no
extra read. A merged PR keeps its recorded patch hash; none is read for it.

A transient failure of that read (`ObserveError::Transient`: a 5xx, a dropped connection,
unavailable credentials) fails the snapshot. The work item fails and is retried with the
usual backoff, so an incomplete merge is not stored as final: the observer does not read
a PR again once it is stored merged. Limits, the budget and credential errors already fail
the snapshot. A failure that would only repeat (`NotFound`, `Query`, `Decode`) keeps the
query's page, marked `files_complete = false` when cut, so one bad PR does not stall its
repository.

The snapshot keeps the PR description to `BODY_MAX` (4,000) characters, followed by up
to 8 lines past the cut that hold a revert mark, so a long description still links the
merge it reverts.

## Backfill

The migration backfills, per scope, from merged PR snapshots whose target is the default
branch (title, merge SHA, files, a renamed file's old path included) and from merged `task_prs` rows not already covered (no
files). It attributes projects and mergers the same way as the writer and links
fix-forwards exactly as `followups::link` does. Neither source holds a PR body, so a
backfilled revert is recognised by its title but linked to nothing.

## Output

`service::process_metrics` reads `delivery_merge_outcomes` (the non-release merges in a
window, each with whether it was reverted or fixed forward) and returns
`delivery.followups` on `GET /v1/metrics`: `window_days`, `provisional_since`, `current`
and `previous` periods, `rate_change_percent` and the last 12 `weeks`, each with merges,
follow-ups, both parts, `rate_per_1000` and `provisional`. The **Delivery health** table at
the top of `/ui/metrics` shows the same, with changes in words (`up 12% (worse)`) and a
12-week strip.

## Known limits

- An untracked PR is recorded only when the engine reads it merged (a webhook, a linked
  PR read). One that only drops out of the open list is not read again.
- Backfilled reverts carry no target; backfilled `task_prs` rows carry no files, so they
  cannot be fixed forward or link a fix-forward until a later observation adds files.
- Fix-forwards compare at most 300 paths per PR.
- A merged PR whose REST file read keeps failing with `NotFound`, `Query` or `Decode`
  keeps the GraphQL page, without old paths.
- The forge does not report who merged, so `forge` means "not by Axle", not a person.
- Fix-forward attribution is a heuristic: a `fix` title touching the same file may fix
  something older or unrelated, and a fix without `fix` in its title is missed.
