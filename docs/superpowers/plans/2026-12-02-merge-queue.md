# Plan: merge queue on main, sharded tests, affected subset on PRs (axl-4796752d)

## Goal

Nothing reaches `main` without passing the full test suite against the exact merge result
(the #98 + #101 break of 2026-12-01 cannot recur), while PR feedback gets faster: PRs run only
the tests their changed paths affect, the merge queue runs everything, both sharded 4 ways.

## What is there today (origin/main 93e6e825)

- **No branch protection, no rulesets** on `main` (`/branches/main/protection` is 404,
  `/rulesets` is `[]`). Anything can merge with red or stale CI.
- Repo settings: merge commits only (squash and rebase off), `allow_auto_merge` on,
  `delete_branch_on_merge` on, `allow_update_branch` off. Public repo in the ReyemTech org,
  so merge queue is available.
- `ci.yml`: jobs `lint` (fmt + clippy, ~1m40s), `rust` (`cargo nextest run --features
  pg-tests`, **~9 min**, compile plus run in one step), `helm` (~10s), `smoke` (Docker build,
  ~4 min). All four skip `release-plz-*` branches with a job-level `if`. Triggers have
  `paths-ignore` for docs.
- Axle's **Merge PR** button (`src/service/delivery/merge.rs`, `src/delivery/github/client.rs`
  `merge()`) calls REST `PUT /pulls/{n}/merge` with `sha` pinned. Readiness requires
  `mergeable_state == clean`.

## Decisions

The owner already chose merge queue over "require up to date" (strict checks would force a
rebase and full re-run of every open PR after each merge). Remaining choices:

**Option A (recommended): one required gate check, `ci-ok`.** An aggregator job that `needs`
every other job, runs `if: always()`, and fails if any needed job failed or was cancelled
(skipped counts as pass). The ruleset requires only `ci-ok`. Shard and matrix job names can
then change without touching the ruleset, and path-skipped jobs never leave a required check
"Expected — waiting" forever.
**Option B:** require `lint`, `rust (1/4)`…`rust (4/4)`, `smoke`, `helm` individually. Every
rename of a job is a ruleset edit, and docs-only PRs hang (see risk 1).

**Axle's Merge PR button under a queue — Option A (recommended): enqueue.** When GitHub
refuses the REST merge because the branch requires a merge queue (405, message mentions the
merge queue), Axle calls GraphQL `enqueuePullRequest(pullRequestId, expectedHeadOid: sha)`,
which keeps the "merge only the head Axle judged" guarantee. Repos without a queue keep the
REST path unchanged; Axle is a product, so other users' repos with queues benefit too.
**Option B:** detect the queue and hide the button with "merge it on GitHub". Less code,
worse for the owner, who merges from the Axle UI.

**Queue shape (owner to confirm):** merge method MERGE (the only one allowed), grouping
ALLGREEN, build up to 5 entries, merge 1–5 per group, wait 1 min for a group to fill,
check timeout 30 min. Batching is safe because the queue tests the combined result.

## Steps (PR-sized)

**PR 0 — prerequisite, separate task axl-cf745679:** de-flake
`codex_probe_failure_stays_ambiguous` and `stop_reports_usage_even_when_stop_hook_active`.
A flaky test in the queue ejects innocent PRs. Do not enable the ruleset before this lands.

**PR 1 — `ci:` restructure ci.yml** (files: `.github/workflows/ci.yml`,
`.config/nextest.toml` new, `scripts/ci/affected-tests.sh` new, `tests/ci_affected.rs` or a
shell test under `tests/`, `CONTRIBUTING.md`, `docs/releasing.md`)
- Triggers: `pull_request`, `push: main`, and **`merge_group`**. Drop `paths-ignore`; a
  `changes` job decides instead (a docs-only PR then still reports `ci-ok`, as a pass).
- `changes` job: on `pull_request`, `git diff --name-only base...head` piped through
  `scripts/ci/affected-tests.sh`, which prints a nextest filterset or `all`. On `merge_group`
  and `push`, always `all`. Outputs: `code` (any non-docs change), `filter`, `helm`, `docker`.
- Path → test-binary map (owner's list, kept in the script, one place):
  - `src/store/**`, `migrations/**` → `binary(store_*) | binary(migrations) | binary(pg_round_trips)`
  - `src/service/wake/**` → `binary(wake_*) | binary(autonomy_*) | binary(hook*)`
  - `src/ui/**`, `templates/**`, `static/**` → `binary(ui*)`
  - `src/bridge/**`, `src/hook/**` → `binary(bridge) | binary(hook*) | binary(adapter*) | binary(driver_*)`
  - `src/install/**` → `binary(install_*)`
  - always add the lib unit tests (`kind(lib)`), they are fast
  - `Cargo.*`, `build.rs`, `.github/**`, `.config/**`, `tests/common/**`, or any path not
    in the map → `all`. Expect many PRs to fall back to `all` at first (service, http, mcp,
    cli, delivery are unmapped); widen the map later from real data, not up front.
- `build-tests` job: one compile, `cargo nextest archive --features pg-tests
  --archive-file nextest.tar.zst`, upload as artifact. Rust-cache as today (save on main only).
- `test` job, matrix `shard: [1, 2, 3, 4]`, Postgres service per shard: install nextest,
  download archive, `cargo nextest run --archive-file nextest.tar.zst --workspace-remap .
  --partition count:${{ matrix.shard }}/4 --profile ci -E "$FILTER"`. With the pg-tests
  feature, every `store_matrix!` test runs on both backends, as asked.
- `.config/nextest.toml` profile `ci`: `fail-fast = false`, JUnit output, `retries = 0`
  (flakes must surface, not hide), a slow-timeout that kills hung tests.
- `lint`, `helm`, `smoke` unchanged except `if:` on the `changes` outputs.
- `ci-ok` gate job (Option A).
- release-plz PRs: keep the `release-plz-*` skip on `pull_request` (skipped = pass for
  `ci-ok`). In `merge_group`, `github.head_ref` is empty, so release PRs get the full run in
  the queue; that is correct (the group may include other PRs) and costs ~6 min.
- Expected timing: build ~4 min (cached), each shard ~1–1.5 min, so full suite ~6 min wall
  instead of ~9; an affected-subset PR ~5 min, bounded by the compile.

**PR 2 — `feat(delivery):` Merge PR enqueues when the branch has a merge queue** (files:
`src/delivery/github/client.rs`, `src/delivery/github/api.rs` (PR `node_id`),
`src/service/delivery/merge.rs`, `src/delivery/github/budget.rs` (GraphQL cost),
`tests/delivery_merge.rs`, `tests/github_client.rs`, `docs/delivery.md`, `docs/web-ui.md`)
- New `MergeRefused::QueueRequired` from the 405 body; on it, call `enqueue()` via the
  existing `graphql()` helper with `expectedHeadOid`. Result `Queued` instead of `Merged`;
  the task page says "Added to the merge queue"; the poller already sees the later merge.
- Verify on a scratch repo with a queue what `mergeable_state` GitHub reports for a ready,
  queue-gated PR. If it is `blocked` rather than `clean`, `not_ready()` must accept it when
  the repo has a queue (read once via GraphQL `repository.mergeQueue(branch)`), or the button
  never enables.
- If dequeued (queue CI failed), surface it: GraphQL review-state query adds
  `mergeQueueEntry { state }`; a follow-up subtask if it grows the PR.
- Must merge **before** the owner turns the ruleset on, or the Axle button breaks that day.

**Step 3 — owner applies the ruleset** (repo setting, not a PR). The plan ships a
`gh api -X POST repos/ReyemTech/axle/rulesets --input ruleset.json` body in CONTRIBUTING's
maintainer notes: target `~DEFAULT_BRANCH`; rules `deletion`, `non_fast_forward`,
`required_status_checks` (`ci-ok`, `strict_required_status_checks_policy: false`, the queue
makes strict redundant), `merge_queue` (shape above). Bypass: none, or repo admins
"for pull requests only" for emergencies (owner's call). Do **not** make the CLA status
required: the CLA workflow never runs on `merge_group`, so queued PRs would hang.

**PR 4 — `docs:`** CONTRIBUTING.md "Merging" section: queue, gate check, how affected tests
are picked, how to force a full run on a PR (touch nothing; use the queue, or a
`ci:full` label read by the `changes` job), stacked PRs, release PRs. Can fold into PR 1.

## Stacked PRs and release-plz

- Only PRs targeting `main` can enter the queue. When the bottom of a `gh stack` merges, its
  head branch auto-deletes and GitHub retargets the next PR to `main`. The retarget fires
  `pull_request: edited`, which CI does not listen to, so the PR keeps its old green checks.
  That is fine: the queue re-tests the real merge result before anything lands. `gh stack
  rebase` still works (merge commits, no squash rewriting).
- release-plz opens its PR with `RELEASE_PLZ_TOKEN` (a PAT), so CI does run for it. The queue
  pushes the merge to `main` as a normal push, so `release-plz.yml` (on push to main) tags
  exactly as today. Verify once on the first release after enabling.

## Verification

- PR 1: open draft PRs that touch only docs, only `src/install/`, only `Cargo.toml`; check
  `ci-ok` passes and the shard logs show the expected filter. Unit-test the path map script
  (table of path lists → expected filter), run in CI.
- Before the ruleset: create the ruleset in **evaluate** mode first (rulesets support it),
  watch a few merges, then switch to active.
- PR 2: tests with a stub GitHub (existing `tests/github_client.rs`
  pattern) for 405-queue → enqueue, enqueue with moved head → `HeadMoved`.

## Risks

1. Required checks plus `paths-ignore` would hang docs-only PRs forever; PR 1 removes
   `paths-ignore` for that reason.
2. Flaky tests bounce queue entries; PR 0 first, and `retries = 0` so they stay visible.
3. Merge-queue REST/GraphQL behaviour (405 wording, `mergeable_state`) is from memory, not
   verified here; PR 2 starts with a scratch-repo check.
4. The affected-subset map can miss a dependency (e.g. a `src/service` change breaking a UI
   test). The queue's full run catches it; the cost is a bounced queue entry, not a broken main.
5. Artifact size: the nextest archive of ~90 test binaries may be several hundred MB;
   upload/download adds ~30s per shard. Acceptable; compress with zstd (default).

## Overlaps with the other two plans, and merge order

- `.github/workflows/ci.yml`: axl-4796752d rewrites it; axl-d9c48e97 adds a vendored-asset
  hash step; axl-dd485d95 adds a shellcheck line. Land 4796752d PR 1 first, rebase the others.
- `.github/workflows/cla.yml`: only axl-d9c48e97 (allowlist `renovate[bot]`).
- New files with no overlap: `harness-compat.yml` + `tests/harness/**` (dd485d95),
  `renovate.json5` + `static/vendor.json` (d9c48e97), `.config/nextest.toml` +
  `scripts/ci/**` (4796752d).
- `CONTRIBUTING.md`: all three add a section; small, trivial conflicts.
- Order: (0) de-flake axl-cf745679 → (1) 4796752d PR 1 ci.yml + gate → (2) 4796752d PR 2
  Axle enqueue → (3) owner applies the ruleset → (4) dd485d95 and d9c48e97 in either order
  (Renovate last is slightly better: its first Actions PR then covers the new workflow, and
  its PRs go through the queue from day one).
