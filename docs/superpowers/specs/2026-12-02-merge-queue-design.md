# Merge queue and sharded CI — design

Status: approved by the owner, task `axl-4796752d`. The plan with the PR-sized steps is
`docs/superpowers/plans/2026-12-02-merge-queue.md`. Owner decisions: a merge queue on `main`
(not "require branches to be up to date"), one required gate check `ci-ok`, Axle's **Merge
PR** button enqueues when a queue is on, repository admins may bypass the ruleset for pull
requests only.

## Why

On 2026-12-01 PRs #98 and #101 were each green against the `main` they branched from and
broke `main` together. `main` had no branch protection and no rulesets, so anything could
merge with red or stale CI. The full test run also took ~9 minutes on every PR, compile and
run in one job.

Success: nothing reaches `main` without the full suite passing on the exact merge result,
and PR feedback is faster than today.

## Shape

- **Queue.** A repository ruleset on the default branch: `merge_queue` (merge commits,
  ALLGREEN grouping, up to 5 entries built and merged per group, 1 minute wait, 30 minute
  check timeout), `required_status_checks` with only `ci-ok`, not strict (the queue already
  tests against the latest `main`), `pull_request` (no direct pushes), `deletion`,
  `non_fast_forward`. The owner applies it once; the body is in CONTRIBUTING.md.
- **One gate check.** `ci-ok` `needs` every job in `ci.yml`, runs `if: always()` and fails
  only on a `failure` or `cancelled` result. A skipped job is a pass, so path-skipped jobs and
  release PRs never leave a required check waiting, and job renames or new shards never touch
  the ruleset.
- **Triggers.** `pull_request`, `merge_group`, `push: main`; no `paths-ignore` (with a
  required check it would hang docs-only PRs forever). A `changes` job decides the work.
- **Affected tests on PRs.** `scripts/ci/affected-tests.sh` maps changed paths to a nextest
  filterset over test binary names; anything unmapped runs everything. The merge queue and
  `main` always run everything, so a dependency the map misses costs a bounced queue entry,
  not a broken `main`. The `ci:full` label forces a full PR run.
- **One compile, four shards.** `build-tests` builds a nextest archive once; `test (N/4)`
  runs `--partition slice:N/4` of the filter, each shard with its own Postgres 17, so
  `store_matrix!` tests cover both backends. The archive is extracted into the checkout so
  the compile-time `env!("CARGO_BIN_EXE_axl")` paths resolve on the shard runner.
- **No retries.** The `ci` nextest profile has `retries = 0`: a flaky test in a queue ejects
  innocent PRs, so flakes must fail visibly and get fixed (prerequisite task `axl-cf745679`).

## Failure behaviour

| Case | Result |
|---|---|
| Any job fails or is cancelled | `ci-ok` fails; the PR cannot enter the queue, or leaves it |
| Docs-only PR | Every job but `changes` skipped; `ci-ok` passes |
| Release PR (`release-plz-*`) | Skipped on the PR, full run in the queue |
| `changes` itself fails | Every job skipped as a dependent; `ci-ok` fails |
| A hung test | Killed after 5 minutes by the `ci` profile; its shard fails |
| Map misses a dependency | PR green on its subset; the queue's full run fails and dequeues it |

## Rollout order

1. De-flake the known flaky tests (`axl-cf745679`).
2. This CI change (PR 1).
3. Axle's Merge PR enqueues on a 405 "merge queue required" (PR 2). It must merge before the
   ruleset is on, or the button stops working that day.
4. The owner applies the ruleset.

## Not done

- No CLA check in the required checks: the CLA workflow does not run on `merge_group`.
- The path map starts narrow (store, wake, ui, bridge/hook, install, per-test files); widen
  it from real misses.
