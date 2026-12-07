# Contributing to Axle

Axle is source-available under the [Elastic License 2.0](LICENSE). Taking part means
following the [code of conduct](CODE_OF_CONDUCT.md). Report security problems privately as
described in [SECURITY.md](SECURITY.md), not in an issue.

## Contributor license agreement

Every contributor signs the [CLA](CLA.md) once. When You open a pull request, a bot comments
with instructions; reply with:

> I have read the CLA Document and I hereby sign the CLA

Signatures are stored on the `cla-signatures` branch. The CLA lets ReyemTech relicense
contributions, which is required because ReyemTech alone offers Axle as a hosted service.

## How to contribute

1. Open an issue first for anything bigger than a small fix.
2. Fork, branch from `main`, and keep each pull request focused.
3. Use conventional commit messages (`feat:`, `fix:`, `docs:`, `ci:`; `feat!:` for breaking changes). release-plz builds the version bump and changelog from them.
4. Update the docs under [`docs/`](docs/README.md) and the `[Unreleased]` section of
   [CHANGELOG.md](CHANGELOG.md) for anything a user would notice.
5. Run the checks below, then open the pull request.

## Checks

Axle builds on stable Rust. The minimum supported Rust version (MSRV) is **1.94**, set as
`rust-version` in `Cargo.toml`; the `msrv` CI job runs `cargo check --all-targets --locked`
on exactly that toolchain. Raise it only when a dependency or a language feature needs a
newer one, and then change `rust-version` and the `dtolnay/rust-toolchain@<version>` line
of the `msrv` job in `.github/workflows/ci.yml` together (the job fails when they differ).

```sh
cargo fmt --check
cargo clippy --all-targets --features pg-tests -- -D warnings
cargo test
# Postgres-backed tests: needs a reachable Postgres
AXL_TEST_PG_URL=postgres://postgres:x@localhost:5432/postgres cargo test --features pg-tests
bash tests/helm.sh     # Helm chart: lint, render and assert every mode (needs helm)
bash tests/smoke.sh    # Docker image end to end (needs docker)
bash scripts/ci/affected-tests.test.sh   # CI path map
cargo deny check       # dependencies: advisories, licenses, sources (needs cargo-deny)
```

CI runs `cargo deny check` (`deny.toml`) when a pull request changes `Cargo.toml`,
`Cargo.lock` or `deny.toml`. Add an exception to `deny.toml` only with a reason next to it.

## Merging

`main` only takes changes through the **merge queue** (once the ruleset under "Maintainers"
below is on). A pull request that is ready (CI green,
CLA signed) is added to the queue, from GitHub or from Axle's **Merge PR** button; the queue
tests the PR merged onto the current `main` plus any PRs queued ahead of it, and merges only
if that combination passes. Two PRs that are each green on their own can no longer break
`main` together.

### The `ci-ok` check

`ci-ok` is the one check the branch rules require. It runs after every other job in
`ci.yml` and passes when none of them failed or was cancelled; a job that was skipped because
it had nothing to do counts as a pass. New jobs go into its `needs`, never into the branch
rules, so renaming or sharding a job never leaves a required check waiting.

### What runs where

| Event | Lint, build, tests | Helm | Docker smoke | cargo-deny (`supply-chain`) |
|---|---|---|---|---|
| Pull request | Test binaries its paths affect, plus all unit tests | If the chart changed | If code or the image changed | If `Cargo.toml`, `Cargo.lock` or `deny.toml` changed |
| Pull request, docs only | Nothing (`ci-ok` passes) | No | No | No |
| Pull request labelled `ci:full` | Everything | Yes | Yes | Yes |
| Merge queue | Everything | Yes | Yes | No |
| Push to `main` | Everything | Yes | Yes | No |

The merge queue and `main` skip cargo-deny so a new advisory never blocks unrelated work;
`cargo-deny-advisories.yml` checks advisories daily and opens an issue when one appears.

`scripts/ci/affected-tests.sh` holds the path map, in one place:

| Changed path | Test binaries |
|---|---|
| `src/store/**`, `migrations/**` | `store_*`, `migrations`, `pg_round_trips` |
| `src/service/wake/**` | `wake_*`, `autonomy_*`, `hook*` |
| `src/ui/**`, `templates/**`, `static/**` | `ui*` |
| `src/bridge/**`, `src/hook/**` | `bridge`, `hook*`, `adapter*`, `driver_*` |
| `src/install/**` | `install_*` |
| `tests/<name>.rs`, `tests/ui/**` | that test's own binary |
| `docs/**`, `*.md` outside `src/`, `LICENSE` | none |
| `tests/harness/**` | none (the `changes` job shellchecks them on every PR) |
| anything else (`Cargo.*`, `build.rs`, `.github/**`, `.config/**`, `tests/common/**`, the rest of `src/`) | everything |

A subset always adds the unit tests (`kind(lib) | kind(bin)`). The map can miss a dependency
(a `src/store` change that breaks a UI test); the merge queue's full run catches that before
it reaches `main`, at the cost of the PR bouncing out of the queue. Widen the map when that
happens. `bash scripts/ci/affected-tests.test.sh` tests the map and runs in CI.

Tests compile once into a nextest archive (`build-tests`) and run in four shards
(`test (1/4)` … `test (4/4)`), each with its own Postgres, using the `ci` profile in
`.config/nextest.toml`: no retries, so a flaky test fails visibly instead of bouncing queue
entries at random.

**Full run on a pull request:** add the `ci:full` label, then re-run the workflow (or push).
The label is read when the run starts.

### Stacked pull requests

Only PRs that target `main` can enter the queue. When the bottom PR of a stack merges, its
branch is deleted and GitHub retargets the next PR to `main`; that PR keeps its earlier
checks, and the queue re-tests the real merge result before anything lands. `gh stack
rebase` works as before.

### Release PRs

release-plz's PRs (`release-plz-*` branches) skip every job on the pull request, so `ci-ok`
passes at once. In the queue they get the full run, since a group can hold other PRs too.

### Maintainers: the `main` ruleset

The queue and the required check are a repository ruleset, applied once by a repository
admin. Repository admins may bypass it for pull requests only (an emergency merge of a PR
past the queue); nobody can push to `main` directly or delete or force-push it. Do not add
the CLA check to the required checks: the CLA workflow does not run in the merge queue, so
every queued PR would wait for it forever.

```sh
gh api -X POST repos/ReyemTech/axle/rulesets --input ruleset.json
```

`ruleset.json` (`15368` is the GitHub Actions app, so only a check from Actions counts; actor
`5` is the repository admin role):

```json
{
  "name": "main",
  "target": "branch",
  "enforcement": "active",
  "conditions": {
    "ref_name": { "include": ["~DEFAULT_BRANCH"], "exclude": [] }
  },
  "bypass_actors": [
    { "actor_id": 5, "actor_type": "RepositoryRole", "bypass_mode": "pull_request" }
  ],
  "rules": [
    { "type": "deletion" },
    { "type": "non_fast_forward" },
    {
      "type": "pull_request",
      "parameters": {
        "required_approving_review_count": 0,
        "dismiss_stale_reviews_on_push": false,
        "require_code_owner_review": false,
        "require_last_push_approval": false,
        "required_review_thread_resolution": false,
        "allowed_merge_methods": ["merge"]
      }
    },
    {
      "type": "required_status_checks",
      "parameters": {
        "strict_required_status_checks_policy": false,
        "do_not_enforce_on_create": false,
        "required_status_checks": [{ "context": "ci-ok", "integration_id": 15368 }]
      }
    },
    {
      "type": "merge_queue",
      "parameters": {
        "merge_method": "MERGE",
        "grouping_strategy": "ALLGREEN",
        "max_entries_to_build": 5,
        "min_entries_to_merge": 1,
        "max_entries_to_merge": 5,
        "min_entries_to_merge_wait_minutes": 1,
        "check_response_timeout_minutes": 30
      }
    }
  ]
}
```

`strict_required_status_checks_policy` stays `false`: the queue already tests each PR against
the latest `main`, so requiring branches to be up to date would only force a rebase and a
full re-run of every open PR after each merge. Before turning the ruleset on, Axle's
**Merge PR** button must know how to add a PR to the queue (it otherwise gets a refusal from
GitHub), and known flaky tests must be fixed.

## Harness compatibility

Axle depends on interfaces it does not control: Codex's app-server JSON-RPC and its
`config.toml` hooks, Claude Code's hook payloads and plugin layout. The `harness-compat`
workflow (`.github/workflows/harness-compat.yml`) runs every night at 06:17 UTC, and by hand
from the Actions tab: it builds `axl`, installs the **latest** release of each harness, and
runs `tests/harness/<harness>.sh`. No check needs a login or an API key.

| Harness | Snapshot (`tests/harness/snapshots/`) | Live checks (throwaway `HOME`) |
|---|---|---|
| Codex | `codex.json`: from `codex app-server generate-json-schema --experimental`, the methods, notifications and fields Axle sends and reads | `axl install --harness codex`; `codex mcp list` lists `axle`; a stdio `codex app-server` loads Axle's four hooks (`hooks/list`) and recognises `thread/resume`, `turn/start`, `turn/steer` and `account/rateLimits/read` with Axle's parameters |
| Claude Code | `claude-hooks.json`: from the Agent SDK's `sdk.d.ts` / `sdk-tools.d.ts`, the hook events Axle registers and the payload fields it reads | `axl install --harness claude-code`; `claude plugin validate` on the Axle plugin; `claude mcp list` shows the plugin's `axle` server connected to a local `axl serve` |

Not covered, for lack of a published schema: Claude Code's statusline input and
`~/.claude.json`, and the Codex hook payload (`tests/fixtures/` pins what Axle has seen).

**When it finds a change**, the run stays green and the `report` job opens one issue per
harness, labelled `harness-compat` and `harness:<name>`, with the version, the failed checks,
the snapshot diff and the Axle files that read that interface. The same finding the next
night adds nothing; a different one adds one comment; the first run that passes again closes
the issue. The run goes red only when a check could not run (an npm install failed three
times, the build broke).

**To resolve an issue**, make Axle work with the new version if it does not, then refresh
the snapshot and commit it in the same PR:

```sh
bash tests/harness/update-snapshots.sh codex        # or claude-code; no argument: both
git diff tests/harness/snapshots/
```

**Running a check locally** needs bash, `jq`, `node` and `npm`; the scripts install the
latest harness into a temporary npm prefix and never touch your `~/.codex`, `~/.claude` or
`~/.axl`. Results land in `out/harness/<harness>/` (exit 0 pass, 1 a finding, 2 could not
run). The scripts never build Axle: set `AXL_BIN` to include the `axl install` checks.

```sh
AXL_BIN=target/debug/axl bash tests/harness/codex.sh
CODEX_BIN=$(command -v codex) bash tests/harness/codex.sh      # your installed Codex instead
CLAUDE_BIN=$(command -v claude) bash tests/harness/claude-code.sh
```

Every pull request shellchecks `tests/harness/*.sh` (in `ci.yml`'s `changes` job). Only a
pull request that changes `tests/harness/` or the workflow runs the checks (never the
report), and there a finding fails the run: a snapshot update must match today's releases.
Other pull requests do not, since the result depends on what was released that day.

## Dependency updates

[Renovate](https://docs.renovatebot.com/) opens the dependency PRs; its config is
[`renovate.json5`](renovate.json5). Nothing merges itself: every Renovate PR goes through CI
and the merge queue like any other, and the owner merges it.

- **Schedule:** Monday before 6am (America/Toronto), at most 5 open Renovate PRs and 2 new
  ones an hour.
- **Groups:** one PR each for Cargo minor and patch updates, GitHub Actions minor and patch
  updates (plus the CI Postgres image, held below 18), and Docker base image updates, plus a
  weekly `Cargo.lock` refresh for transitive crates. Cargo bumps also raise the floor in
  `Cargo.toml`.
- **Majors**, including a 0.x minor such as `rmcp` 0.9 to 0.10, open nothing until someone
  ticks them on the **Dependency Dashboard** issue; each then gets its own PR, labelled
  `major`.
- **Action pinning:** Renovate pins every workflow `uses:` to a commit digest and bumps the
  digests in the Actions group. `release.yml` is left out: its actions are pinned to SHAs by
  hand, and a bump updates both `release.yml` and `[dist.github-action-commits]` in
  `dist-workspace.toml` (see [docs/releasing.md](docs/releasing.md)).
- **Commit types:** Cargo bumps are `chore(deps):`, Actions bumps `ci(deps):`, Docker bumps
  `chore(docker):`. None of these start a release (see `release_commits` in
  `release-plz.toml`); they appear in the next release's changelog.
- **Security fixes** (from GitHub's vulnerability alerts) skip the schedule and the groups,
  are labelled `security`, and are `fix(deps):`, so merging one starts a release PR.
- Not tracked: the Helm chart's image tag (the release sets it), `dtolnay/rust-toolchain@stable`
  (a channel), the `msrv` job's `dtolnay/rust-toolchain@<version>` (it follows `rust-version`; see
  [Checks](#checks)), and the cargo-dist version in `dist-workspace.toml` (bumping it means
  re-running `dist init`; do it by hand).

When a grouped PR breaks on one crate, exclude that crate with a temporary `packageRules`
entry, or ask Renovate to retry from the Dashboard once it is fixed.

## Where things are

[docs/architecture.md](docs/architecture.md) maps the source tree. Design records for larger
changes live in [docs/superpowers/](docs/README.md#design-records); new phases get a design
doc there before they are built (see [ROADMAP.md](ROADMAP.md)).
