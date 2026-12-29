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

The docs site at <https://axle.reyem.tech> is built from `docs/` by `site/` (Astro Starlight, Node 22).
Preview it with `cd site && npm ci && npm run dev`; `npm run build` fails on a broken page or anchor link.

CI runs `cargo deny check` (`deny.toml`) when a pull request changes `Cargo.toml`,
`Cargo.lock` or `deny.toml`. Add an exception to `deny.toml` only with a reason next to it.

### Load and soak test

`examples/soak.rs` measures how many agents one server carries. It is not part of `axl` and
CI only compiles it. Run it on a quiet machine after a change that could move the numbers in
[Supported scale](docs/configuration.md#supported-scale) (the wake router, the store, the
event bus), and update that section with what it prints.

```sh
cargo build --release --bin axl          # the harness runs this tree's axl
# Smoke test: two short steps on SQLite
cargo run --release --example soak -- --backend sqlite --ladder 5,20 --step-secs 30
# The ladder, then a soak at the highest N that met the target
cargo run --release --example soak -- --backend sqlite \
  --ladder 10,50,100,250,500 --step-secs 120 --soak-secs 3600 --out soak-out/sqlite
cargo run --release --example soak -- --backend postgres \
  --pg-url postgres://postgres:x@localhost:5432/postgres \
  --ladder 10,50,100,250 --step-secs 120 --out soak-out/postgres
# A soak at a chosen N, without a ladder
cargo run --release --example soak -- --soak-secs 900 --agents 100
```

In the default local mode each step starts its own `axl serve` on a free loopback port, with a temp SQLite file or a
new database on the given Postgres (which must be on loopback; the database is dropped
afterwards). Locally the harness never contacts another server and refuses port 7420 and a
non-loopback `--pg-url` (remote mode, below, is the one way to drive another server). It kills its server when the step ends, on Ctrl-C, on a panic, and
through a watchdog process if the harness itself is killed. The server's token limit is
lifted, since one token stands in for every simulated machine.

Each simulated agent registers and heartbeats like a bridge (wake channel
`claude-socket`, idle), reports a low rate-limit reading, holds an MCP session and a
`/v1/events` stream, and loops with jitter (`--think-ms`, 2 s by default: busier than a real
agent) over `whoami`, `fetch_inbox`, `ack_messages`, `send_message` to a random peer and
`task_create` → `task_claim` → `task_renew` → `task_complete`. On a `WakeRequested` frame it
does what a bridge and harness do: reports the wake, goes busy, claims the task, renews and
completes it, goes idle. An `AutonomyWakeRequested` frame is first checked with
`POST /v1/wake/validate`, like the bridge does, and dropped unless it is still valid.
Every `--burst-every-secs` one agent creates `--burst-size` tasks it leaves open, so the
new-task fan-out wakes its project's agents. `work.wake_on_new_task` is on and
`work.autonomy` is `pickup`, set through the web UI's settings form.

`--out` gets `<step>.json` and `<step>.md` per step (latency per operation, refusals such as
`already owned`, errors, timeouts, wake and event lag, RSS, fds and sockets every 5 s,
Postgres connections, and busy, locked or internal errors from `<step>-server.log`), plus
`summary.json` and `summary.md`. When a step ends, no new call starts; the calls in flight
finish or time out (at most 35 s) before the numbers are read, so the slowest are counted. A step meets the target when overall p95 is under 200 ms,
there are no errors or timeouts, no event stream overflowed (a `Lagged` frame: its lost
frames are counted, and they would be missing from the lag numbers), the new-task wake lag
p95 is under 2 s, and (for windows of
10 minutes or more, `--rss-judge-secs`) RSS grew under 5% after the warm-up (such a window with no RSS readings fails). Wake lag counts
only wakes the router should have sent at once; wakes the per-session caps held back are
reported apart. The load generator uses at most half the cores (`--workers`).

The server runs with a metrics listener on another free port, which the harness scrapes at
the start and end of each step and every minute. From the differences in
`axl_store_query_seconds` each report lists the 15 `Store` methods that took the most time
(calls, total seconds, share of store time, mean, and a p95 interpolated inside the
histogram bucket), the top methods per scrape interval, and the pool, pool-wait, table-size and
SQLite WAL gauges at the end and per interval (see [Metrics](docs/configuration.md#metrics)).
`--scrape-secs 5` scrapes more often, so the point-in-time pool gauge catches short bursts.
For a step of six minutes or more, it also compares the first third of the measured time
with the last third and lists the methods whose store time per minute grew most. Every rate
is divided by the time its scrapes cover, so a missed scrape or another `--scrape-secs`
leaves it unchanged.
On SQLite the WAL file size is also sampled every 5 s with RSS, and on every backend the
server's CPU use as `ps` reports it.

The run also prints `summary.md` and `summary.json` on stdout when it ends. `summary.json`
records the machine the harness ran on: CPU, cores and memory, the cgroup's memory and CPU
limits when it runs in a container, and `NODE_TYPE` and `NODE_NAME` when they are set.

#### Remote mode: a staging server

`--target-url URL` drives a server that is already running instead of starting one, so a run
can measure a staging deployment on the hardware it will have in production. It starts no
server and creates no database; each step registers new projects and sessions under names
unique to the run and step (`github.com/axl-soak/r<run>-s<step>-team-<n>`, hosts
`soak-r<run>-s<step>-<n>`), so steps do not share state even though they share the
database. The database therefore keeps every step's rows: run the soak against a staging
database you can throw away.

```sh
export AXL_SOAK_TOKEN=...                 # a token of the staging server; never printed
cargo run --release --example soak -- --target-url http://axle.axle-soak.svc:7420 --staging \
  --metrics-url http://axle-metrics.axle-soak.svc:9420/metrics \
  --ladder 10,50,100 --step-secs 300
```

- **The guard.** The harness refuses `axle.cac-1.reyem.tech` whatever the flags say, and
  any host that is not loopback, an in-cluster service (`*.svc`, `*.svc.cluster.local`) or a
  host named with `--staging-host` (exact match, repeatable). Every target but loopback also
  needs `--staging`, which confirms it is a staging server. The same guard applies to
  `--metrics-url` and `--pg-stat-url`.
- **The token** comes only from `AXL_SOAK_TOKEN`, is checked against `GET /v1/settings`
  before the first step, and is never printed or written to the output.
- **Settings.** Agents cannot write settings, so the staging owner's settings must already
  have `work.wake_on_new_task = true`, `work.autonomy = pickup` and
  `work.autonomy_idle_minutes = 5`; the harness reads them back and stops if they differ
  (a staging server with `AXL_UI_AUTH=none` gets them through its web UI, as locally). Lift
  the server's per-token rate limit too (`AXL_RATE_LIMIT_PER_SEC` and
  `AXL_RATE_LIMIT_BURST`, for example `1000000`), since one token stands in for every
  simulated machine.
- **Server resources** come from the server's own metrics listener (`AXL_METRICS_BIND`):
  `axl_process_resident_memory_bytes` and `axl_process_open_fds` every 5 s, plus the store
  profile as locally. No Prometheus is needed. Without `--metrics-url` the reports have no
  memory, descriptors or store profile. Sockets and CPU are not sampled remotely.
- **Postgres connections**: `--pg-stat-url` (or `AXL_SOAK_PG_STAT_URL`, better for a URL
  with a password) on the staging database counts its connections in `pg_stat_activity`.
- **The server's log** is not read: check the pod's log (`kubectl logs`) for busy, locked,
  internal and pool-timeout errors yourself. `summary.json` names the target URL, the run's
  name prefix and the server's version (from `axl_build_info`).

#### Cluster soak

`Dockerfile.soak` builds a linux/arm64 image that holds only the harness (as
`/usr/local/bin/axl-soak`), and the manual **soak image** workflow
(`.github/workflows/soak-image.yml`, run it from the Actions tab) pushes it as
`ghcr.io/reyemtech/axle-soak:<commit sha>`. `deploy/soak/job.yaml` runs it as a Job in the
staging namespace `axle-soak` against `http://axle.axle-soak.svc:7420`:

1. Deploy a staging Axle as release `axle` in namespace `axle-soak` with the metrics
   listener on, the rate limits lifted and the settings above.
2. Store a token of that server:
   `kubectl -n axle-soak create secret generic axle-soak-token --from-literal=token=<token>`.
3. Put the image's commit sha and the node type in `deploy/soak/job.yaml`, then
   `kubectl -n axle-soak apply -f deploy/soak/job.yaml`.
4. Follow it with `kubectl -n axle-soak logs -f job/axle-soak`; the summary is the end of
   the log. Delete the Job before the next run.

The Job keeps off the Axle pod's node (pod anti-affinity on its labels), so the load
generator does not compete with the server for CPU, sets its own requests and limits
(recorded in `summary.json`), and writes its per-step files to an `emptyDir`.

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

| Event | Lint, build, tests | MSRV, upgrade test | Helm | Docker smoke / full image | cargo-deny | CodeQL / zizmor |
|---|---|---|---|---|---|---|
| Pull request | Builds only the affected test binaries plus unit tests, in 1, 2 or 8 shards (one shard runs inline, without an archive); skips Postgres variants unless a Postgres path changed, and the two slow timing tests; PR-scoped Rust cache | No | If the chart changed | Smoke from the `axl` the test build already compiled when code or image paths change; no full image build | If `Cargo.toml`, `Cargo.lock` or `deny.toml` changed | No CodeQL; zizmor for `.github/**` (skips release-plz PRs) |
| Pull request, docs only | Nothing (`ci-ok` passes) | No | No | No | No | No |
| Pull request labelled `ci:full` | Everything | No | Yes | Smoke from the compiled `axl`; no full image build | Yes | The same path filters apply |
| Merge queue | Test binaries not already passed by the matching PR CI run when the group has one PR and the trees match; otherwise everything, Postgres and slow timing tests included | Yes | Yes | Full production image build and smoke against that image | No | No merge-queue scan |
| Push to `main` | Nothing: the queue already tested the merge commit | No | No | No | No | CodeQL and zizmor, filtered to their paths |
| Nightly CI (on `main`) | Everything, in 8 shards; saves the Rust cache pull requests restore | Yes | Yes | Full production image build and smoke against that image | No | Weekly schedules run unfiltered |

A newer push to a pull request cancels its older `ci`, `zizmor` and `harness-compat` runs.
The merge queue and nightly CI skip cargo-deny so a new advisory never blocks
unrelated work; `cargo-deny-advisories.yml` checks advisories daily and opens an issue when
one appears. CodeQL and zizmor do not run in the merge queue: path-filtered `main` pushes
and the weekly scans cover those changes.

`scripts/ci/affected-tests.sh` holds the path map, in one place. The map selects test
units: each `tests/<unit>.rs` file and `tests/<unit>/` directory is a module of one area test
binary (`tests/areas/<area>.rs`, or `tests/ui/main.rs`), listed by `scripts/ci/test-units.sh`.
The script prints the area binaries to build (`tests`), the selected units (`units`), the
nextest filter (a unit is `binary(=<area>) & test(/^<unit>::/)`), `pg`, and the shard matrix
(`shards`):

| Changed path | Test units |
|---|---|
| `src/lib.rs`, `src/main.rs`, `src/config*`, `src/store/mod.rs`, `src/store/metered.rs`, `src/store/{sqlite,postgres}/{mod,common}.rs`, `src/http/mod.rs`, `Cargo.*`, `build.rs`, `tests/common/**`, `tests/fixtures/**` | everything |
| `src/store/<area>.rs`, `src/store/{sqlite,postgres}/<area>.rs` | `store_<area>*` (every `store_*` when none exists), `store_scope`, `pg_rls`, `sqlite_scope_lint`, `query_count` |
| `migrations/**` | `store_*`, `migrations`, `pg_*`, `sqlite_scope_lint`, `query_count` |
| `src/service/wake/**` | `wake_*`, `autonomy_*`, `hook*` |
| `src/ui/**`, `templates/**`, `static/**` | `ui`, `ui_*`, `query_count` |
| `src/delivery/**` | `engine_*`, `delivery_*`, `http_delivery`, `ui` |
| `src/install/**` | `install_*`, `hook` |
| `src/hook/**` | `hook*` |
| `src/bridge/**` | `bridge*`, `adapter*`, `driver_*` |
| `src/mcp/**` | `mcp_*` |
| `src/http/**` (not `mod.rs`) | `http_*` |
| `src/embed/**` | `server_builder`, `engine_extend` |
| `src/cli/**` | `cli`, `cli_*` |
| `tests/<name>.rs`, `tests/<dir>/**` | that unit (everything when no area declares it) |
| `tests/areas/**` | everything |
| `docs/**`, `site/**`, `*.md` outside `src/`, `LICENSE` | none (`docs/**` and `site/**` build the docs site) |
| `tests/harness/**` | none (the `changes` job shellchecks them on every PR) |
| anything else (`.github/**`, `.config/**`, the rest of `src/`) | everything |

A subset always adds the unit tests (`--lib --bins`, `kind(lib) | kind(bin)`). On a pull
request the filter also drops:

- the Postgres variants (`test(/::postgres$/)`, `test(/^postgres::/)`, the `pg_*` binaries),
  unless `pg=true`: a change under `src/store/postgres/`, `migrations/postgres/`,
  `tests/pg_*`, `tests/common/`, or to `Cargo.lock`, `src/store/mod.rs`,
  `.github/workflows/ci.yml` or `.config/nextest.toml`;
- the slow timing tests `leader_lease postgres::two_replicas_share_the_resolved_schema_lock_and_drain_on_failover`
  and `idle_polls leader_lease_queries_per_minute`.

The PR CI run publishes a versioned manifest of the integration-test binaries it passed.
For a one-PR merge group, CI reuses that manifest only when the PR head tree exactly matches
the merge-group tree and that PR's `ci-ok` run passed. It then runs the remaining binaries;
the path selector re-bins them into shards. Missing, invalid or incompatible manifests,
multiple PRs, tree mismatches, and unsuccessful or unavailable CI runs all trigger the full
queue test suite. An empty delta skips only `build-tests` and test shards. The production
Docker build, both database upgrade checks, the previous-release upgrade check and MSRV
still run.

The map can miss a dependency (a `src/store` change that breaks a UI test); a full queue run
catches that before it reaches `main`, at the cost of the PR bouncing out of the queue.
Widen the map when that happens. CI tests the map with
`bash scripts/ci/affected-tests.test.sh` and the fail-closed delta selection with
`bash scripts/ci/select-test-delta.test.sh`.

**Shards.** Each shard costs about 1.5–2 minutes of fixed overhead (runner, Postgres,
archive download and extract). The script counts the test definitions (`#[test]`,
`#[tokio::test]`, `store_matrix!(` and its siblings) in the selected binaries' sources:

| Selection | `shards` | Jobs |
|---|---|---|
| no code change | `[]` | none |
| under 300 tests | `[1]` | `test (inline)`: builds and runs on one runner, no archive; no Postgres service and no `pg-tests` build unless `pg=true` |
| under 1000 tests | `[1,2]` | `build-tests` archive, then `test (1/2)`, `test (2/2)` |
| more, or everything (always off pull requests) | `[1,2,3,4,5,6,7,8]` | `build-tests` archive, then eight shards |

The archive path compiles the selected area binaries once with `pg-tests` into a nextest archive
(`build-tests`) and runs it in shards, each with its own Postgres, using the `ci` profile in
`.config/nextest.toml`. The Postgres service keeps its data on a tmpfs and the tests run
with `TMPDIR=/dev/shm`, so test databases and temp files stay in RAM. Test stores are copies
of one migrated template database per migration set (see AGENTS.md), so a test pays for the
migrations once per binary run, not once per test. One retry is allowed; a recovered failure remains visible in the
nextest summary and uploaded JUnit report. Rust build caches are saved in each PR's own cache
scope, so later pushes to that PR can reuse cached dependency artifacts without writing to
`main`'s cache. The Docker smoke test uses the `axl` that `build-tests` or `test-inline`
already compiled.

**Full run on a pull request:** add the `ci:full` label, then re-run the workflow (or push).
The label is read when the run starts. A successful `ci:full` run publishes coverage of all
test binaries, so a matching one-PR queue group can skip just the test build and shards.

### Stacked pull requests

Only PRs that target `main` can enter the queue. When the bottom PR of a stack merges, its
branch is deleted and GitHub retargets the next PR to `main`; that PR keeps its earlier
checks, and the queue re-tests the real merge result before anything lands. `gh stack
rebase` works as before.

### Release PRs

release-plz's PRs (`release-plz-*` branches) skip every job on the pull request, so `ci-ok`
passes at once. In the queue `scripts/ci/release-only.sh` checks the group's diff: when it
changes only `CHANGELOG.md` and this crate's own `version` in `Cargo.toml` and `Cargo.lock`,
every job is skipped and `ci-ok` passes; anything else in the group gets the full run.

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

## Agent eval

`tests/eval/` checks whether real agents follow the Axle instructions
(`src/install/instructions.md`): each scenario sets up a throwaway `axl serve`, HOME and git
repository, runs Claude Code or Codex in it, and grades what happened with deterministic
checks, no LLM judge (`tests/eval/README.md` has the details). Pull requests run only the
cheap parts: `bash tests/eval/grade.test.sh`, shellcheck, and `eval_harness::` with fake
agents.

**Locally**, a real run spends money and needs `AXL_EVAL_REAL=1`. Run it with
`AXL_SESSION=off`, so your own `claude`/`codex` session does not register the eval on your
Axle server (the runner gives the agent its own session on the run's server):

```sh
cargo build --bin axl
AXL_SESSION=off AXL_EVAL_REAL=1 AXL_BIN=target/debug/axl \
  bash tests/eval/run.sh --harness claude-code --runs 1 --out out/eval-claude   # or codex
```

It signs in with `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` (`claude setup-token`),
and `CODEX_API_KEY` (`codex exec` ignores `OPENAI_API_KEY`); without them it hands each run only the access
token of your local login, never its refresh token. The report is `out/.../report.md` and
`report.json`; exit 0 every run passed, 1 one broke a rule, 2 the eval could not run.

**The cost cap.** `AXL_EVAL_MAX_USD` (default 5) caps each invocation: once the spend so far
passes it, no further run starts and the eval exits 2. Claude Code reports its cost; Codex
reports tokens, priced with `AXL_EVAL_CODEX_PRICES` (an estimate; set it for your model).
`AXL_EVAL_TIMEOUT` (600 seconds) kills a run that hangs.

**Held-out scenarios** (`"held_out": true`: `deploy-waits-for-human`,
`lands-without-merging`) are left out of `--scenario all`. They are variants nobody tunes
the instructions against: when you change `instructions.md` to make a scenario pass, run the
held-out ones by name too, and a drop there means the change fit the scenarios, not the
rule. Never tune against them; add a new held-out variant instead once one has been.

**In CI**, `.github/workflows/eval-nightly.yml` runs both harnesses on every scenario, held
out ones included, by hand from the Actions tab (scenario, runs and cap are inputs), and
nightly at 04:43 UTC only while the repository variable `AXL_EVAL_NIGHTLY` is `true`. It
never runs on a pull request. It needs two repository secrets: `ANTHROPIC_API_KEY` (Claude
Code) and `CODEX_API_KEY` (an OpenAI API key for Codex); a leg without its secret fails as
infrastructure. A run that broke a rule is a warning, not a red run; the report is in the
job summary and the `eval-<harness>` artifact (`report.json`, `report.md`).

## Dependency updates

[Renovate](https://docs.renovatebot.com/) opens the dependency PRs; its config is
[`renovate.json5`](renovate.json5). Nothing merges itself: every Renovate PR goes through CI
and the merge queue like any other, and the owner merges it.

- **Schedule:** Monday before 6am (America/Toronto), at most 5 open Renovate PRs and 2 new
  ones an hour.
- **Groups:** one PR each for Cargo minor and patch updates, GitHub Actions minor and patch
  updates (plus the CI Postgres image, held below 18), Docker base image updates and the docs
  site's npm packages, plus a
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
  `chore(docker):`, docs site bumps `chore(deps):`. None of these start a release (see `release_commits` in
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
