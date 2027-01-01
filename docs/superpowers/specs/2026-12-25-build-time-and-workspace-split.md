# Build time and the workspace split (axl-22179111)

**Status:** analysis and plan. No product code changes. Phase 1 (sections 1–7) is static
analysis: each number there is marked **measured** (counted from the tree, `cargo tree` or
git history) or **estimated**. Phase 2 timed the builds on a quiet machine with
`scripts/dev/build-timings.sh`; see [Measured](#measured-phase-2-2026-12-25). **Its result:
no-go on the split for now; turn incremental compilation back on for builder slots first.** It supersedes the crate sketch in
`2026-12-10-local-build-speed-design.md`, which had no dependency graph behind it.

## Summary

- **Graph (measured).** All 31 top-level modules under `src/` form one strongly connected
  component: every module reaches every other. So the split cannot just follow folders. But
  against the layout below there are only **35 module-pair back-edges at 139 call sites**.
  Most are a constant, a pure function or a wire type in the wrong module.
- **The one real knot is `service` ↔ `delivery`.** `service` makes 213 references into
  `delivery` and `delivery` makes 62 back. They go into one crate, `axl-engine`. Splitting
  them would mean trait inversion over `TaskService`, `DeliveryService` and `Lifecycle`. That
  is not worth doing in the first round.
- **Layout:** `axl-core` → `axl-client` (alongside) and `axl-store` → `axl-engine` →
  `axl-server` → the `axle-mcp` facade and binaries. `src/service` goes into `axl-engine`.
  `src/cli` goes into `axl-client`, because `hook` and `cli` import each other.
- **Moving files is optional.** Each new crate's `lib.rs` can mount the existing directories
  with `#[path]` (`crates/axl` already builds `../../src/main.rs` this way). Each crate also
  re-exports its dependencies' modules under their old names, so `crate::store::…` keeps
  resolving. Then the split touches only about 40 files and no file moves, and open PRs keep
  rebasing.
- **crates.io: stop publishing (option b).** `axle-mcp` has **133 downloads in total**
  (measured, crates.io API). `axl-core` is already taken by someone else. Publishing six
  internal crates would also force a real file move, because `cargo package` refuses files
  outside the package root.
- **Effort (estimated):** about 2 agent-days of small preparation PRs in today's single
  crate, about 2–3 agent-days for the split PR, and an optional 2 days to give each crate its
  own tests.
- **Measured (Phase 2):** with incremental on, every one-line edit costs about 13 s to a
  binary whichever layer it is in, and 37 s to every test binary. With
  `CARGO_INCREMENTAL=0` (builder briefs today) it is 96 s and 269 s. Cold build 157 s, cold
  test build 222 s more. The split's upside is bounded by those 13 s.
- **Expected gain (Phase 1 estimate):** the split shortens the warm
  edit-build loop, not cold builds. Over the last 30 days, **34 % of commits** touched only
  `axl-server`, only `axl-client`, or only tests. With the split, each of those skips at
  least the store and the engine (about 215k lines), or the whole server half. Commits that
  touch `store` (27 %) gain little.

## Size today (measured, `wc -l`)

| Proposed crate | Top-level modules | Files | Lines |
|---|---|---|---|
| `axl-core` | `domain clock shared version` | 28 | 8,809 |
| `axl-client` | `client session_mode usage latest_release statusline install daemon hook bridge node check cli` | 139 | 56,283 |
| `axl-store` | `store settings schedule` (+ moved bits, below) | 173 | ~96,400 |
| `axl-engine` | `service delivery events events_public egress config metrics` | 179 | ~118,500 |
| `axl-server` | `http mcp ui embed supervise archive health` | 101 | 60,643 |
| binaries | `main.rs lib.rs` | 2 | 2,886 |
| **src total** | | 622 | **343,560** |
| `tests/` | 11 area binaries + `crates/axl/tests` | 258 entries | **267,595** |

The task brief gave 282k lines for `src/` and 229k for `tests/`. Raw `wc -l` gives more,
because it counts comments and blank lines too.

## 1. Module dependency graph

Scripts, outside the repo, in `/private/tmp/claude-501/s/624931414798/scratchpad/22179111/`:

- `modgraph.py <repo> [--json]` builds the edge list. It counts `crate::<m>` anywhere,
  including inside `use crate::{a, b::c}` groups, and `super::` chains that climb above the
  top-level module. It strips line comments. An edge is marked test-only when every site of
  it sits after the file's first `#[cfg(test)]`.
- `scc.py` computes strongly connected components.
- `items.py <repo> A B` lists what A uses from B, with `file:line`.
- `vis.py` and `impls.py` do the visibility and orphan-rule audits (section 4).
  `crates.py` holds the module → crate map.

**Result:** 220 edges and one strongly connected component holding all 31 modules. This
stays true with test-only edges removed. The full edge list, as `source -> target(reference
count)`:

```
archive -> store(2), shared(1)
bridge -> shared(23), hook(20), domain(19), version(10), usage(9), session_mode(4), client(3), statusline(2), install(1), cli(1), latest_release(1)
check -> shared(2), client(1)
cli -> client(51), shared(34), bridge(32), version(26), daemon(15), node(8), install(5), domain(4), hook(2), session_mode(2), store(2), check(1), usage(1), clock(1), service(1)
client -> bridge(6), domain(4), version(4), shared(4)
config -> delivery(4), shared(1), supervise(1)
daemon -> client(3), install(2)
delivery -> store(116), domain(98), service(62), shared(19), settings(18), clock(15), metrics(15), events(4), config(3), mcp(2), embed(2), http(1), bridge(1)
domain -> shared(2)
embed -> service(32), http(28), domain(12), delivery(8), metrics(7), mcp(7), events(5), config(5), store(4), ui(3), shared(2), clock(2), settings(2), usage(1)
events -> delivery(4), domain(4), metrics(4), store(3), clock(1), settings(1)
events_public -> domain(2), events(2), settings(1), service(1)
health -> clock(2), metrics(1), store(1)
hook -> bridge(40), shared(30), session_mode(11), domain(8), version(7), install(7), cli(6), client(4), daemon(4), statusline(4), latest_release(3), usage(2), check(1)
http -> service(108), domain(73), delivery(55), store(42), mcp(22), ui(15), version(14), events(7), shared(5), usage(5), settings(4), bridge(4), metrics(4), config(3), embed(3), supervise(3), archive(3), clock(2), check(1), health(1), events_public(1)
install -> client(5), hook(3), bridge(2), version(2)
latest_release -> client(2), version(1), install(1)
mcp -> service(45), domain(26), store(15), http(6), shared(4), embed(4), bridge(2)
metrics -> health(3), service(2), store(2), clock(2), version(2), domain(1), http(1)
node -> shared(6), bridge(5), client(5), version(4), session_mode(3), usage(2), hook(1), config(1), install(1), daemon(1)
schedule -> domain(1), settings(1)
service -> delivery(213), store(196), domain(192), clock(36), shared(32), settings(29), events(27), metrics(18), mcp(16), http(15), config(14), egress(11), usage(6), bridge(4), check(4), events_public(2), schedule(1), embed(1)
session_mode -> shared(4), client(4), bridge(1), domain(1)
settings -> service(9), store(6), delivery(5), schedule(5), domain(3), hook(1), shared(1), install(1)
shared -> domain(6), bridge(1)
statusline -> install(4), bridge(3), usage(1), shared(1)
store -> domain(335), delivery(29), settings(9), shared(9), config(3), clock(2), service(2), metrics(1)
supervise -> config(5), http(1), store(1)
ui -> service(149), domain(141), store(113), delivery(69), http(53), settings(41), events(6), shared(5), hook(4), config(3), clock(2), mcp(2), usage(2), metrics(2), cli(1), install(1), schedule(1), health(1), version(1)
usage -> shared(7), domain(6), client(4), hook(3), version(2), bridge(1)
version -> shared(1)
```

What the graph says:

- **The client half is already clean.** The `server` feature split (`src/shared/`, CI's
  `thin` job) means no client module imports a server module. The only exception is
  `cli/install.rs:732-735`, which sits behind `#[cfg(feature = "server")]`. So the client
  and server halves can compile in parallel.
- **`store` mostly points down.** It makes 335 references to `domain`. Its upward edges are
  small: 29 sites into four pure `delivery` files, plus one function each in `service`,
  `metrics` and `config`.
- **`service` and `delivery` belong together.** `delivery/engine/runner.rs` drives
  `TaskService`, `DeliveryService` and `Lifecycle`. `service` calls `delivery::engine::{decide,
  restack, github}`.
- **`http`, `ui`, `mcp` and `embed` all share `http::AppState`.** `ui` refers to it 41
  times, and `http` mounts `ui::routes`. They form one crate for now.

## 2. Proposed crate layout

```mermaid
flowchart BT
  core[axl-core: domain clock shared version<br/>+ wire types moved from bridge/usage/check]
  client[axl-client: client bridge hook install daemon node usage check cli statusline session_mode latest_release]
  store[axl-store: store + sqlite + postgres + migrations, settings, schedule<br/>+ delivery stages/followups/landing/regions]
  engine[axl-engine: service + delivery + events + events_public + egress + config + metrics]
  server[axl-server: http mcp ui embed supervise archive health + templates + static]
  facade[axle-mcp: lib facade re-exports, bin axl = src/main.rs, all tests]
  thin[axl: bin axl-thin]
  client --> core
  store --> core
  engine --> store
  server --> engine
  facade --> server
  facade --> client
  thin --> client
```

Changes from the starting sketch, driven by the graph:

| Sketch | Change | Why |
|---|---|---|
| `axl-domain` | renamed **`axl-core`**; holds `shared` and `version` too | `domain` ↔ `shared` already point at each other. The client needs both. |
| `axl-delivery` own crate | **merged into `axl-engine`** with `service` | the 213/62 two-way references (above) |
| `src/service` placement | **`axl-engine`** | It is the business layer that `http`, `mcp`, `ui` and `embed` call. It sits on `store`. |
| thin binary with `cli` | **`cli` lives in `axl-client`** | `hook/upgrade.rs:91-186` calls `cli::upgrade`, `cli::install::refresh_with`, `cli::Prompt`. `cli` calls `hook`. |
| `settings` (5.2k lines) | **`axl-store`** | `store` uses `settings::{SettingScope, StoredSetting, Effective, …}` in `metered.rs`, `cache.rs` and the backends. Its 22 upward references are constants and validators (fixes 7–9). |
| `config` | **`axl-engine`**; `Backend` and `PgUrls` move into `store` | `store/mod.rs:126`, `store/postgres/mod.rs:129` |
| `metrics` | **`axl-engine`** | It reads `service::leader::LeaderLease` and `service::autonomy::rules::Hold`. `store` gets a trait instead (fix 5). |
| `axl-client` | depends on `axl-core` only | This keeps the thin build and parallel compilation. |
| `axl-server` → `axl-client` | **not allowed** | 9 server→client edges are wire types. Move them to `shared` (fix 17), as AGENTS.md already prescribes. |

Embedded assets follow their crate. `migrations/` goes with `axl-store`, for
`sqlx::migrate!` and the `build.rs` `rerun-if-changed`. `templates/` and `static/` go with
`axl-server`, for askama and `include_bytes!`. With `#[path]` crate roots (section 7), these
stay where they are: point at them with `migrate!("../../migrations/…")` and an
`askama.toml` `dirs = ["../../templates"]`.

A later step, not round one: move `ui` (38k lines, all 75 askama templates) into its own
crate, so a template edit stops recompiling `http`, `mcp` and `embed`. That needs
`AppState`, `Shutdown`, `RateLimiter`, `AuthToken` and `ApiError` in a lower crate first.

## 3. Back-edges that block the layout

**35 module pairs, 139 sites (135 outside tests)**, measured with `modgraph.py` against the
layout above. They are grouped below by fix. "Move down" means: move the item to the lower
crate and leave a `pub use` at the old path, so callers do not change.

| # | Back-edge (sites) | Example | Smallest fix |
|---|---|---|---|
| 1 | `shared → bridge` (1) | `shared/labels.rs:4` `bridge::sanitize_label` | Move `sanitize_label` into `shared`. |
| 2 | `cli → store/service` (3) | `cli/install.rs:732-735` `mint_local_token` (cfg server) | The binary passes a `mint_token` callback in (`InstallEnv` / `LoginHooks` already carry hooks). |
| 3 | `store → delivery` (29) | `store/sqlite/delivery.rs:9` `stages::{STAGE_RANK_SQL, completion_target}`, `store/sqlite/delivery_merges.rs:8` `followups::*`, `landing::MAX_DEPTH` | Move `delivery/{stages,followups,landing,regions}.rs` (1.5k lines, pure, only `domain` and `hunks`) into `axl-store`. Move the one function in `store/delivery.rs:20-26` that needs `engine::model::{PrSnapshot, CrState}` and `auto_complete::{landing_commit, parent_chain}` up into `delivery`. |
| 4 | `store → service` (2) | `store/sqlite/registry.rs:807`, `store/postgres/registry.rs:691` `EffectsService::backoff` | Move the 3-line pure function down. |
| 5 | `store → metrics` (1) | `store/metered.rs:25` `Arc<Metrics>` | Trait inversion: `trait StoreObserver { fn store_query(&self, m: &str, took: Duration) }` in `store`, implemented by `Metrics`. |
| 6 | `store → config` (3) | `store/mod.rs:126` `config::Backend`, `store/postgres/mod.rs:129` `PgUrls` | Move both types down. |
| 7 | `settings → service` (9) | `settings.rs:1081` `duplicates::MIN_SCORE`, `:1223` `embeddings::PROVIDERS`, `:2208` `context::MAX_LAYER`, `:3533-3613` `registry::{canonical, valid_name, sha256_hex}` | Move the constants and pure functions down. |
| 8 | `settings → delivery` (5) | `settings.rs:1726` `tier_presets::CUSTOM_PREFIX`, `:2806` `RiskTiers`, `:3518/3606` `registry_rule::{parse_rule, check_permission}` | Move `risk_tiers.rs` and `tier_presets.rs` (830 lines; they use `settings` and `store::normalize_glob`) down, plus the parser half of `registry_rule.rs`. **The largest preparation step.** The alternative is a validator table that `axl-engine` registers at startup. |
| 9 | `settings → hook/install` (2) | `settings.rs:1189` `hook::CODEX_OPENING_PROMPT`, `:2080` `install::Harness::ALL` | Move the constant and the `Harness` enum to `shared`. |
| 10 | `settings → schedule` (5) | `settings.rs:1848` `schedule::When::parse` | Put `schedule.rs` (488 lines, uses `domain` and `settings`) in `axl-store`. |
| 11 | `service/delivery → mcp` (18) | `service/region_overlap.rs:21` `mcp::defuse`, `service/tasks.rs:98` `mcp::invisible`, `delivery/engine/project.rs:638` | Move `defuse`, `invisible` and `Labels` to `shared::untrusted`. |
| 12 | `service/delivery/metrics → http::Shutdown` (15) | `service/github_app_sync.rs:24`, `metrics.rs:29` | Move `Shutdown` (a `watch::Sender<bool>` wrapper, `http/mod.rs:189`) to `axl-core`. |
| 13 | `service → http::rate_limit` (2) | `service/mcp_proxy.rs:39` `RateLimiter` | Move `http/rate_limit.rs` to `axl-engine`. |
| 14 | `delivery → http::AppState` (1) | `delivery/engine/runner.rs:22,79` `from_state(&AppState)` | Move the constructor into `http` as a free function. |
| 15 | `service/delivery → embed` (3) | `service/embeddings/mod.rs:31` `embed::{Job, JobContext, JobError}`, `delivery/engine/observe.rs:853` `panic_message` | Move the job trait and `panic_message` into `axl-engine`. |
| 16 | `metrics → health` (3), `config → supervise` (1) | `metrics.rs:393`, `config.rs:750` `SUPERVISED_ENV` | Move `health.rs` (484 lines) into `axl-engine`. Move the constant into `config`. |
| 17 | engine/server → client wire types (30) | `service/usage.rs:15-16` `usage::{prices, report}`, `http/v1.rs:32` `usage::report`, `http/v1.rs:2188` `check::Report`, `service/specs.rs:12` `check::specs::Expect`, `mcp/mod.rs:149` `bridge::workspace::{*_HEADER, decode}`, `service/identity.rs:90` `bridge::project::is_folder_hash`, `service/engine_health.rs:541` `bridge::short_hostname`, `ui/usage.rs:105` `usage::money` | Move `usage::{report, limits, prices, money}`, `check::{report, specs}` types, the `bridge::workspace` header codec and the three bridge helpers into `shared`. The client re-exports them. |
| 18 | `ui → hook/install/cli` (6) | `ui/agent_context.rs:167` `hook::preview_session_start`, `ui/settings.rs:1767` `Harness::ALL`, `ui/github_credentials.rs:805` `cli::github::token_template_url` | `Harness` goes with fix 9 and the URL helper moves to `shared`. For `preview_session_start`, move the session-start text builder to `shared`. |
| 19 | Orphan rule: inherent impls on another crate's type (3) | `mcp/knowledge.rs:150,171` `impl PostInput`, `impl ListInput` (types in `service/knowledge.rs`); `delivery/github/client.rs:225` `impl MergeMethod` (type in `domain`) | Move each impl block next to its type, or make it free functions. |

Inside `axl-engine`, `service` ↔ `delivery` and `events` → `delivery` stay as they are.
Inside `axl-server`, `http` ↔ `ui` ↔ `mcp` ↔ `embed` stay as they are. Both groups are
cycles inside one crate.

The worst of these: **#3** (29 sites, but mechanical), **#8** (moves real logic below the
engine), and **#17** (28 sites across five modules).

## 4. `pub(crate)` and private items across the crate lines

Measured with `vis.py`. It indexes every `fn/struct/enum/const/static/trait/type/mod`
declaration with its visibility. For each `crate::<m>::…::Leaf` path whose source and target
land in different proposed crates, it reports the leaf when no declaration of that name in
the target module is plain `pub`. It matches by name only, with no type resolution. Method
names like `default` and `from` are false positives and are left out below.

| Proposed crate | `pub(crate)` | `pub(super)` |
|---|---|---|
| core | 2 | 0 |
| client | 21 | 26 |
| store | 58 | 1,256 (backend area modules; they stay crate-local) |
| engine | 160 | 73 |
| server | 97 | 214 |
| **total** | **338** | 1,569 |

`pub(crate)` keeps meaning "inside this crate". Only items reached from another crate need
widening. **There are 14 such items**, besides the ones the fixes in section 3 already move:

`store::{IO_TIMEOUT, LeaderConnection, completes_into_delivering, query_terms, search_text}`
(from `service/leader.rs:16`, `delivery/engine/rules.rs:2082`,
`service/knowledge.rs:482-489`); `service::{EmbedJob, approved_in, short}` (from `embed`
and `ui`); `shared::seal::{hex, unhex}` (from `delivery/seal.rs:180`);
`embed::supervisor::panic_message` (fix 15); `service::registry::{canonical, valid_name,
sha256_hex}` (fix 7).

Cross-crate reference volume by crate pair (name occurrences, measured): engine→core 952,
store→core 932, engine→store 902, server→engine 681, server→core 542, server→store 350,
client→core 272. After the fixes in section 3, no edge points up.

What this audit does not catch, and the first `cargo check` will: `pub` items inside a
private `mod`, macros (`macro_rules!` defined in one crate and used in another needs
`#[macro_export]`), and `#[cfg(test)]` helpers reached across crates. Every
`…::tests::<helper>` reference found stays inside one crate, all of them within
`delivery`/`service`, so none crosses a line.

## 5. Compile-cost sources visible without building

| Source | Count (measured) | Note |
|---|---|---|
| `Store` trait | **516 async methods** under `#[async_trait]` | Implemented by `SqliteStore`, `PostgresStore`, `MeteredStore` (4.9k lines) and the test `PausingStore` (4.0k lines). That is about 2,000 boxed futures, all in one crate today. |
| `#[async_trait]` total | 121 uses | |
| `sqlx::query*()` runtime calls | **2,175** | No `query!` macros and no `.sqlx/` cache, so builds need no database and no offline mode. |
| `sqlx` macros feature | `migrate!` (2) + `derive(FromRow)` (5, `store/process_metrics.rs`) | `cargo tree -i libsqlite3-sys` shows that the `sqlx-macros` proc macro pulls **`sqlx-sqlite` with bundled SQLite (C), rustls-ring and tokio, built for the host**. Phase 2 confirmed they compile twice, but each copy takes about 1.3 s, so the fix is not worth it: a runtime `Migrator` built from `include_str!`, plus 5 hand-written `FromRow` impls, then drop `sqlx/macros`. |
| askama | 75 `#[derive(Template)]`, 102 template files, 5,937 lines | All in `ui`. Any template edit recompiles the whole `axle-mcp` crate today. |
| rmcp | 31 `#[tool]`, 2 `#[tool_router]`/`#[tool_handler]` | |
| axum | 275 `.route(` calls | One large router type in `http/mod.rs`. |
| serde | 809 derive lines; schemars 86 `JsonSchema`; clap 25 | |
| proc-macro crates | 22 (serde, askama, clap, rmcp, schemars, sqlx, thiserror, tokio, time, async-trait, …) | |
| deps | 293 unique packages (normal + build) | |
| `build.rs` | trivial: sets `AXL_TARGET`, reruns when `migrations/` changes | It never reruns on Rust edits. |
| `include_str!`/`include_bytes!` | 55 | The static assets are 792 KB and the migrations 1.2 MB. |
| Profiles | `dev`: `debug = "line-tables-only"`, deps `debug = false` | Already lean. Incremental is cargo's default (on). The repo has no `.cargo/config.toml`, linker override or `codegen-backend`; this machine's user-level `~/.cargo/config.toml` sets `build.build-dir` on the external volume and `build.jobs = 4`. |
| Tests | 11 area binaries (+1 thin) | Each links the whole `axle` library. 267k lines of test code rebuild after **any** library edit, because cargo does not skip dependents when a dependency changes only internally. |

The prior spec (`2026-12-10-local-build-speed-design.md`) has **no valid timings**: both cold
builds were interrupted. Since then, PR #484 cut the integration-test binaries from 202 to
11, which that spec recommended. The memory notes put a full nextest run at about 22 min.

**Where the split helps, and where it does not (estimated).** Cargo rebuilds every
dependent crate whenever a dependency changes, so a crate split pays off only for edits
above the bottom of the graph. Git history over the last 30 days (2,488 non-merge commits,
measured) shows the lowest proposed crate each commit touches:

| Lowest crate touched | Commits | Skips after the split |
|---|---|---|
| core | 118 (5 %) | nothing |
| store | 676 (27 %) | client (56k) |
| engine | 821 (33 %) | store (96k) + client |
| server | 307 (12 %) | store + engine (215k) + client |
| client only | 305 (12 %) | all server crates (276k) |
| tests only | 258 (10 %) | every library crate |

A crate split also lets rustc's front end, which is serial within one crate, run on several
crates at once (`client` alongside `store` → `engine` → `server`). Pipelining starts each
dependent once its dependency's metadata is ready. How much that buys is unknown until
Phase 2.

## 6. crates.io

Today: `crates.yml` runs `cargo publish --locked` at the root after the dist `Release`
succeeds. Only `axle-mcp` publishes. `crates/axl` is `publish = false`. release-plz is
`git_only` and never publishes. Docs advertise `cargo install axle-mcp --locked` and
`cargo binstall axle-mcp` (`docs/getting-started.md:17-18`, `docs/cli.md:100,118,731`).
`axl upgrade` detects a cargo install and suggests the cargo command
(`tests/cli_upgrade.rs:569,590`). There are 133 downloads in total.

| | (a) Publish every internal crate | (b) Stop publishing to crates.io |
|---|---|---|
| Cargo.toml | Each crate gets `version.workspace`, `license`, `description`, `repository` and its own `include`. Path dependencies also carry `version = "=0.3.x"`. | Every package is `publish = false`. Drop `[package.metadata.binstall]`, or leave it for `binstall --git`. |
| Layout | **Real file moves are required**: `cargo package` refuses files outside the package root, so `#[path]` crate roots and the shared `migrations/`/`templates/` paths cannot be used. The move-everything PR and its open-PR risk come back. | `#[path]` crate roots work, with no file moves. |
| Names | `axl-core` is **taken** on crates.io. `axl-store`, `axl-engine`, `axl-server`, `axl-client`, `axle-core` and `axle-store` were free on 2026-12-25. Safer: an `axle-mcp-*` prefix (not checked). Reserve all 5 before the first release. | n/a |
| release-plz.toml | One `[[package]]` per crate: `release = true`, `changelog_update = false`, `git_tag_enable = false`. Only `axle-mcp` keeps the changelog and the `v{version}` tag. | Unchanged (`git_only`). Mark every package `release = false`, except the one carrying the version. |
| crates.yml | Run `cargo publish --workspace --locked` (stable since cargo 1.90, MSRV 1.94 is fine). It publishes in dependency order. A partial failure leaves a half-published version that cannot be re-published under the same number. | **Delete** `crates.yml` and the `CARGO_REGISTRY_TOKEN` secret. Delete ROADMAP's "Trusted Publishing" item. |
| dist | `precise-builds` already set. Add nothing (internal crates have no binaries). | Same. |
| Docs/code | Unchanged | Remove the cargo rows from `getting-started.md` and `cli.md`, and the crates.io badge from `README.md`. Change the cargo-install message in `axl upgrade` to recommend switching to Homebrew or the shell installer, and update `tests/cli_upgrade.rs`. Rewrite the crates.io sections of `docs/releasing.md`. |
| Last release | n/a | Publish one final `axle-mcp` whose README says it is the last crates.io release, with no yank. Existing installs keep working, and `axl upgrade` tells them where to go. |
| Ongoing cost | Five more crates.io packages to keep reserved, versioned and in order on every release. Each internal API becomes semi-public on docs.rs. | None |

**Recommendation: (b).** The crates.io audience is tiny, and Homebrew plus the shell
installer cover every release target. (b) is also what makes the no-move split possible.

## 7. Effort and open-PR risk

| Step | What | Effort (estimated) |
|---|---|---|
| A. Preparation, in today's crate | Fixes 1–19 as 4–6 small PRs (each a "move down + `pub use`"). Each can merge alone and keeps behaviour, and `cargo check -p axl` keeps passing. Do #8 and #17 first; they are the largest. | ~2 agent-days |
| B. Split | Add `crates/axl-{core,client,store,engine,server}/Cargo.toml` and a `lib.rs` of `#[path = "../../../src/store/mod.rs"] pub mod store;` lines plus `pub use axl_core::{domain, shared, …};` re-exports. That keeps every `crate::x::…` path resolving, so almost no body edits. `src/lib.rs` becomes a facade: `pub use axl_server::*;` etc., so the 4,467 `axle::` references in `tests/` and `main.rs` stay. Split the features: `server` → the dependency on `axl-server`, `pg-tests` passed through. Widen the 14 items, fix 3 orphan impls, set askama `dirs`, `migrate!` paths and `build.rs` rerun paths. Update CI (`thin` job → `cargo check -p axl-client -p axl`), `justfile` lint lines, Dockerfiles (they COPY `crates/`), `deny.toml`, `scripts/ci/test-units.sh`, `docs/architecture.md` and `AGENTS.md`. | ~2–3 agent-days, one PR |
| C. Optional | Move each area's tests to the lowest crate they need (e.g. `store*` binaries → `axl-store` dev-deps), so a `ui` edit stops relinking the store tests. `tests/common` becomes a dev-only crate. | ~2 agent-days |
| D. crates.io (b) | Docs, `crates.yml`, upgrade hint. | ~0.5 agent-day |

**Open-PR risk.**

- **With `#[path]` roots (recommended): low.** No file moves. Open PRs conflict only where
  they also touch `src/lib.rs`, `Cargo.toml` or one of the ~25 files whose items move in
  step A.
- **A PR that adds a new top-level module needs one more line**, in the owning crate's
  `lib.rs`. A new import that crosses crate lines upward fails `cargo check`, as the `thin`
  job does today.
- **With real moves (needed for option a): high.** About 2,490 commits landed in 30 days
  (about 80 a day). Git's rename detection replays edits to moved files, but files that open
  PRs add at old paths land in the wrong crate. The move PR would have to be generated by a
  script and landed in a drained queue. The open PRs now are #759 (25 files), #755 (38 files)
  and #748 (release).
- **Step A PRs are ordinary small PRs.** They overlap only with work in the same files;
  declare `paths` on their tasks.

## Measured (Phase 2, 2026-12-25)

**Setup.** Apple M4, 10 cores, 24 GB RAM, macOS (Darwin 27.2). rustc 1.101.0 (2026-12-22),
cargo 1.101.0, stable only. Measured on main at `0a97e2e` plus this branch's doc commit.
Every target dir and build dir was on the external volume
(`/Volumes/ReyemTech/cargo-build/timings/target-<config>`, build-dir pinned to the same
place). The user-level `~/.cargo/config.toml` sets `build.jobs = 4`, so **every number is at
`-j4`**, the way builders run. No other cargo or rustc ran during the timed steps (checked
with `pgrep -x` before each stage and with a 20 s watcher during them). Wall-clock seconds.
Warm steps are the **median of 3 runs**; cold steps say how many runs they are.

**Probes.** The script's probe appends an unused `const` (the compiler must re-check the
crate, but codegen is reused). A second probe, run by hand, puts
`std::hint::black_box(N);` into a function body (`TaskService::create` in
`src/service/tasks.rs`, `HomeView::of` in `src/ui/home.rs`), so the touched code is
generated again. "→ all tests" is timed right after "→ build", so it is the extra cost on
top of the build; edit → all tests from a fresh edit is the sum of the two columns.

| Step | Incremental on | Incremental off |
|---|---|---|
| Cold `cargo build` | **157 s** (median of 3: 156, 157, 158) | 131 s (1 run) |
| Cold `cargo test --no-run` (after the cold build) | **222 s** (median of 3: 220, 222, 228) | 180 s (1 run) |
| Cold thin `cargo build -p axl` (after the two above, deps shared) | 18 s (median of 3) | 16 s (1 run) |
| `axle-mcp` lib unit inside the cold build (`--timings`) | 120 s of 157 s; deps done at 35 s | – |
| Target dir after build + all tests | 14 GB | 8.7 GB |

Warm one-line edits, incremental on (median of 3, seconds):

| Edit (layer) | → `cargo build` | → all tests, extra | → `--test ui` only |
|---|---|---|---|
| `src/domain.rs` (core) | 13.7 | 24.0 | 12.8 |
| `src/store/sqlite/tasks.rs` (store) | 13.2 | 23.8 | 12.8 |
| `src/service/tasks.rs` (engine) | 13.3 | 23.6 | 12.9 |
| `src/ui/home.rs` (server) | 13.3 | 24.2 | 13.7 |
| `templates/home.html` (askama) | 12.5 | 22.9 | 11.8 |
| `src/cli/status.rs` (client) | 13.4 | 24.2 | 12.9 |
| Function-body edit, `service/tasks.rs` | 17.1 | 28.7 | – |
| Function-body edit, `ui/home.rs` | 17.1 | 29.4 | – |
| `cargo test --no-run --lib` only, after a const edit + build | 9.1 (of the 24 s) | – | – |

The first body-edit run of each file was slower (19.1/54.3 s and 32.9/73.2 s); the two
runs after it agreed to 0.2 s, so the median is the steady state.

Warm edits, **incremental off** (`CARGO_INCREMENTAL=0`, what builder briefs set today),
median of 3:

| Edit | → `cargo build` | → all tests, extra | → `--test ui` only |
|---|---|---|---|
| `src/store/sqlite/tasks.rs` | 95.9 | 172.9 | 103.2 |
| `src/ui/home.rs` | 96.1 | 175.8 | 103.1 |

Not measured in Phase 2 (they need a nightly toolchain): M6 Cranelift, M7 `-Ztime-passes`,
M8 `-Zmacro-stats`, M10 `-Zthreads`. Phase 3 below covers them. M11 needs `cargo-llvm-lines`
(not installed). M9 is Linux only.

Other findings from the `--timings` HTML:

- **The host-side sqlx copy is real but cheap.** `libsqlite3-sys` (build script) and
  `sqlx-sqlite` each build twice; each copy takes about 1.3 s. Not worth the section 5 fix.
- **`aws-lc-sys` is the largest dependency:** its build script runs 20.6 s in the cold build
  (6.6 s → 27.2 s). It comes from `reqwest` 0.13's default rustls provider (`aws-lc-rs`),
  while `ring` is also built. Whether it sits on the cold critical path was not checked.
- **The cold test build is one long serial crate plus a tail.** The lib (141 s) and its
  `cfg(test)` copy (114 s) build side by side from 8 s; then the 11 area binaries take
  17–40 s each, four at a time, from 148 s to 222 s.

### What this means

- **Incremental compilation is the big lever, not the split.** With it on, any one-line
  edit is about **13 s to a binary** and about **37 s to every test binary** (13 + 24). With
  it off, as builders run today, the same edit is **96 s** and **269 s** (96 + 173): 7× slower.
  It costs about 5 GB more per slot (14 vs 8.7 GB after build plus all tests). The 30–40 GB
  per slot that led to `CARGO_INCREMENTAL=0` on 2026-12-02 was with about 200 test binaries;
  there are 11 now, and the installer's stale-cache sweep (`docs/local-cargo-cache.md`)
  exists.
- **Where the edit lands does not matter today.** Core, store, engine, server, template and
  client edits all cost the same 12.5–13.7 s. That is the fixed cost of re-checking one
  343k-line crate and linking. A function-body edit adds about 4 s of codegen. So the split's
  ceiling on the build loop is these ~13 s: an edit in `axl-server` would skip re-checking
  store and engine, perhaps saving 5–8 s per edit (estimated; without `-Ztime-passes` we
  cannot say how much of the 13 s is front end).
- **The all-tests loop is mostly test code, not the library.** The extra 24 s after a build
  is about 9 s for the `cfg(test)` lib copy (measured with `--lib`) and about 15 s for the
  11 area binaries. The split alone (step B) does not shrink either; only step C (tests per
  crate) would.
- **Cold builds are short.** About 2.6 minutes for the binary and 3.7 more for every
  test binary, against about 22 minutes to *run* the full nextest suite. Build time is not
  where a full test run goes.
- **Incremental off is faster cold** (131 vs 157 s build, 180 vs 222 s tests, single runs),
  which fits CI, which builds from scratch.

### Recommendation

**No-go on the workspace split for now. Do the quick win first.**

1. **Turn incremental back on for builder slots** (drop `CARGO_INCREMENTAL=0` from build
   briefs; keep it in CI and for one-shot cold builds). Measured gain: edit → binary
   96 → 13 s, edit → all tests 269 → 37 s. Watch per-slot disk for a week; the sweep and
   the 11-binary layout should hold it near the measured 14 GB.
2. Optional, small: switch `reqwest` to the `ring` rustls provider to drop `aws-lc-sys`
   from cold builds (up to 20 s, unverified on the critical path).
3. **Revisit the split only if** the incremental loop still hurts after (1). Its upside is
   now bounded at roughly 5–8 s of a 13 s build loop for edits above `store` (estimated),
   for 4–7 agent-days of work. Before deciding, run M7 (`-Ztime-passes`) with a nightly to
   see how much of the 13 s is front end; if most of it is link or fixed overhead, the split
   buys almost nothing.

## Measured (Phase 3: nightly)

Run on 2026-12-30 at `f162cc3d4` on an Apple Silicon Mac (10 CPUs) with
`scripts/dev/build-timings.sh` (`cranelift`, `passes`, and a `-Zthreads` stage). Toolchains:
stable `rustc 1.101.0` (the `incr-on` baseline) and nightly `rustc 1.103.0-nightly (86e1353db
2026-12-29)`. Machine load at each stage start was 5 to 10 (1-minute average). Edit rows are
the mean of 3 runs and cold rows are single runs, all in seconds. Raw data:
`/Volumes/ReyemTech/cargo-build/timings-nightly/results.tsv`.

### M6 Cranelift vs incremental on

Every dependency built with the Cranelift backend.

| Step | incr-on (stable) | Cranelift (nightly) |
|---|---|---|
| Cold `cargo build` | 300.8 | **123.0** |
| Cold `cargo test --no-run` | 414.3 | **246.1** |
| Cold thin build (`-p axl`) | 25.3 | 24.8 |
| Store edit: build / all tests / `--test ui` | 15.4 / 28.4 / 14.8 | 20.6 / 52.0 / 32.2 |
| Service edit: build / all tests / `--test ui` | 15.6 / 27.4 / 14.7 | 26.3 / 53.9 / 33.0 |
| UI edit: build / all tests / `--test ui` | 15.1 / 27.7 / 15.4 | 34.5 / 61.7 / 27.0 |

**Caveat: the Cranelift edit rows are not a verdict on edits.** During that stage, other
builders' `cargo nextest` and `cargo check` runs started on the same machine, and load
rose to 11–13. The incr-on baseline ran earlier with no other builds running. Cold builds
roughly halve, a gap large enough to hold up under the noise. **Open item:** rerun M6 edits
on an idle machine.

### M10 Parallel front end (`-Zthreads`, lib only)

| `-Zthreads` | Full lib rebuild | Lib edit (mean of 3) |
|---|---|---|
| 1 | 128.5 (invalid, see below) | **14.3** |
| 4 | 39.3 | 17.7 |
| 8 | 52.3 | 24.4 |

**The full-rebuild column does not compare like with like.** The script deleted the target
dir just before the threads=1 run, so that run's 128.5 s also compiled every dependency. The
threads=4 and threads=8 runs reused those dependencies. Between 4 and 8, the comparison is
fair: threads=8 is slower, because `codegen_crate` grows from 25 s to 34 s. The script now
builds the dependencies once, untimed, before the loop. The edit column was measured warm
and stands: on an edit, every value above 1 costs time. **Open item:** rerun the threads
stage with warm dependencies to get a valid threads=1 rebuild time.

### M7 Front end vs codegen vs link (`-Ztime-passes`, one-line lib edit)

A lib edit takes about **10–12 s** in total:

| Pass | Seconds |
|---|---|
| `expand_crate` (macro expansion) | **2.9** |
| `generate_crate_metadata` | **2.5** |
| Incremental save (`serialize_dep_graph`, result cache) | about 1.5 |
| Monomorphization and symbol partitioning | about 1.6 |
| Name resolution | 0.5 |
| `type_check_crate` | 0.3 |
| `codegen_crate` + `LLVM_passes` | 0.1 |
| `link_binary` | 0.2–1.0 |

The `ui` test binary rebuilds in about 2.5 s after an edit (`link_binary` takes 0.6 s of
that). In a cold lib build (63 s), type check takes 16 s and codegen plus LLVM take 27 s.

### M8 Macro volume (`-Zmacro-stats`, lib)

| Macro | Uses | Lines generated |
|---|---|---|
| `#[derive(Template)]` (askama) | 76 | **168,281** |
| `#[derive(Deserialize)]` | 740 | **157,956** |
| `#[async_trait]` | 55 | 70,433 |
| `serde_json::json_internal!` | 10,765 | 45,735 |
| `#[derive(Debug)]` | 1,836 | 20,887 |
| `#[derive(Clone)]` | 1,504 | 19,753 |
| `format!` | 4,799 | 17,770 |

askama's `include_bytes!` also embeds 1.75 MB of templates and static files.

### Recommendation (Phase 3)

- **The per-edit lib cost is macro expansion and metadata, not type check or codegen.** Of
  the 10–12 s, about 5.4 s is `expand_crate` plus `generate_crate_metadata`, and under
  0.5 s is type check plus codegen.
- **Candidates to move out of the hot crate:** askama `Template` (168k lines) and serde
  `Deserialize` (158k). A crate that holds the templates or the wire types would take this
  expansion off every edit elsewhere.
- **More `-Zthreads` slow the edit loop** (14.3 → 17.7 → 24.4 s for 1, 4, 8), so do not
  recommend it there. Whether it helps full rebuilds is unproven until the warm-deps rerun:
  the 128 → 39 s comparison included the dependency build in the threads=1 time.
- **Cranelift** halves cold builds. Decide on it for edits only after the idle rerun.

## TLS provider (axl-b75aaf12)

**Result: no-go.** Building reqwest and rmcp on ring instead of aws-lc-rs saves a median of
**4.6 s** per cold build (baseline median 173.6 s, ring median 169.0 s). The gate was 10 s,
so the manifest stays on aws-lc-rs.

**Critical path.** In baseline, aws-lc-sys's build script (about 18 s, starting at 6 s) is on
the critical path: aws-lc-sys → aws-lc-rs → rustls (its second, aws-lc build) → reqwest →
rmcp → the axle-mcp lib, which starts at about 31.7 s. With ring the lib starts at about
26.9 s. The other dependencies fill most of the 18 s at `-j4`, so the lib starts only about
4.8 s earlier. The axle-mcp lib itself (about 139 s, the same in both variants) is about 80%
of the build. Shaving dependencies cannot move cold builds much further.

**Method.** Same machine and toolchain as Phase 2 (Apple M4, rustc 1.101.0), on
main `9576dbd17` (plus this task's spec file, no source change), 2026-12-30. The ring variant changed
only the manifest: reqwest `rustls` → `rustls-no-provider`, and rmcp `reqwest` →
`reqwest-tls-no-provider`. It compiles unchanged and would panic at the first client build.
We ran 3 cold `cargo build --timings -j4` runs per variant, interleaved (baseline, ring, …),
with `CARGO_INCREMENTAL=1`. Each variant had its own target dir and build dir
(`/Volumes/ReyemTech/cargo-target/agent-coordination/tls-measure/{baseline,ring}`), deleted
before each run. Before each run, `pgrep -x cargo` and `pgrep -x rustc` were empty, and a
watcher found no other cargo during any run. Times are cargo's own `Total time`.

| Run | Variant | Total (s) | axle-mcp lib starts (s) | aws-lc-sys build script (s) |
|-----|----------|-----------|-------------------------|-----------------------------|
| 1 | baseline | 173.4 | 31.6 | 18.0 |
| 1 | ring | 169.0 | 26.9 | — |
| 2 | baseline | 173.8 | 31.6 | 17.7 |
| 2 | ring | 168.3 | 26.7 | — |
| 3 | baseline | 173.6 | 31.8 | 18.0 |
| 3 | ring | 171.7 | 27.5 | — |
| **median** | baseline | **173.6** | 31.6 | 18.0 |
| **median** | ring | **169.0** | 26.9 | — |

Switching would also have cost runtime code: a provider-install helper at every
`reqwest::Client` construction site (about 87), a clippy ban, and losing X25519MLKEM768 on
outbound TLS. Those costs are not worth 4.6 s. The `cmake clang` lines in the Dockerfiles
stay. Revisit only if the axle-mcp lib shrinks enough to make dependencies dominate a cold
build.

## Askama templates crate spike (axl-15d41c83)

**Result: stopped at Stage 0.** The idea was to move the 78 `#[derive(Template)]` structs
and `templates/` into their own crate, and keep it only if the edit loop dropped by 30 % or
more. The ceiling probe makes every derive expand to an empty template. Even then, the
src/ui touch `cargo build` drops only **14.8 %** (11.25 s → 9.58 s). So no layout of the
templates can reach the 30 % gate, and Stages 1 and 2 were not built.

| Loop | Build base (s) | Build ceiling (s) | Build Δ | Check base (s) | Check ceiling (s) | Check Δ | Max RSS build base → ceiling |
|------|---------------:|------------------:|--------:|---------------:|------------------:|--------:|------------------------------|
| template touch (`templates/home.html`) | 11.19 | ≥ 9.58 | ≥ −14.4 % | 10.14 | ≥ 8.75 | ≥ −13.7 % | 4.84 GiB → — |
| src/ui touch (`src/ui/home.rs`) | 11.25 | 9.58 | −14.8 % | 10.43 | 8.75 | −16.1 % | 4.80 → 4.26 GiB |
| store touch (`src/store/sqlite/tasks.rs`) | 11.33 | 9.57 | −15.5 % | 10.39 | 8.72 | −16.1 % | 4.80 → 4.22 GiB |
| clean build (`cargo build`) | 171.70 | not run | — | — | — | — | 9.58 GiB → — |

Times are the best of 3 `real` seconds from `/usr/bin/time -l`. RSS is the largest
`maximum resident set size` of the 3 runs, in GiB. `check` means `cargo check --all-targets`,
whose max RSS went from 3.39 to 2.96 GiB on both touch loops. No row's three runs spread by
more than 5 %.

**Reading the table.**

- **Every touch loop costs the same.** A touch with no edit makes rustc rerun the whole
  `axle-mcp` lib: incremental reuses the queries, but macro expansion runs again every time.
  That is why template, src/ui and store rows match, and why the askama share (about 1.7 s) is
  the same in each. A real edit adds type checking and codegen on top, so askama's share of a
  real edit is lower than 15 %.
- **The template row in the ceiling column is a bound, not a measurement.** The ceiling
  reads no template files. In a split crate, a template edit would rebuild
  `axle-ui-templates` and then rerun `axle-mcp`, which depends on it. So it costs at least
  the src/ui ceiling time.
- **The clean build was not rerun.** The protocol times clean builds only for the baseline
  and the final configuration. A split would not make a clean build any faster: the same
  derives still expand once.

**Method.** Same machine as Phase 2 (10 cores, `CARGO_BUILD_JOBS=4`, incremental on), rustc
1.101.0, main `c8bc4723a` plus this task's spec file, 2027-01-01. Build dir was
`/Volumes/ReyemTech/cargo-build/slot1` for every run, and `pgrep -x cargo` was empty before
each batch. Each loop ran one warm-up build, then three `touch <file>; cargo …` runs.

The ceiling was a throwaway local branch, never pushed. It rewrote every
`#[template(path = …)]` to `#[template(source = "", ext = "html")]` (77 derives). The 78th,
gallery's inline `<option>` loop, was already inline and tiny, and stayed as it was. The
branch compiled with warnings only and needed no other change.
`scripts/dev/build-timings.sh edits` was not run: it builds each configuration cold into
its own target dir under `$OUT`, which would have meant a cold build on the internal disk.

**For the React epic (axl-e33fb271).** Removing askama entirely saves at most about
**1.7 s (15 %)** per warm edit-loop build and about **1.7 s (16 %)** per
`cargo check --all-targets`. It also lowers peak rustc RSS by about **0.55 GiB** on a build
and **0.43 GiB** on a check. Its effect on a clean build was not measured. Build time alone
does not justify the move.

**Verdict: revert**

## Measurement plan (to run on a quiet machine)

Run on one idle machine (`pgrep -x cargo` empty), on main at one commit, with the toolchain
pinned (record `rustc -V`). Keep a separate `CARGO_TARGET_DIR` per configuration, so the
caches cannot mix, and pin `CARGO_BUILD_BUILD_DIR` per slot as usual. Run each warm step 3
times and take the median. `scripts/dev/build-timings.sh` automates everything below. It
writes `target/build-timings/results.tsv` and the `cargo --timings` HTML, refuses to run
beside another cargo (`FORCE=1` overrides), and restores every edited file from git.

| # | Step | Command | Records |
|---|---|---|---|
| M1 | Cold build, incremental on | `CARGO_TARGET_DIR=$T/incr-on cargo build --timings` | Wall time. The `axle-mcp` unit's time and its share of the critical path. The top-10 dependencies. Whether `libsqlite3-sys` and `sqlx-sqlite` appear twice (host proc-macro copy, section 5). |
| M2 | Cold test build | `cargo test --no-run --timings` | Wall time for all 11 area binaries plus lib and bin tests, and the per-binary times. |
| M3 | Cold thin build | `cargo build -p axl --timings` | The client half alone, the lower bound for `axl-client`. |
| M4 | Warm one-line edits (incremental on) | For each of `src/domain.rs` (core), `src/store/sqlite/tasks.rs` (store), `src/service/tasks.rs` (engine), `src/ui/home.rs` (server), `templates/home.html` (askama), `src/cli/status.rs` (client): append `#[allow(dead_code)] const _BUILD_TIMING_PROBE_N: u32 = N;` (for the template, a newline), then time `cargo build`, `cargo test --no-run`, and `cargo test --no-run --test ui` separately, and `git checkout -- <file>`. | The edit → binary and edit → all-tests loops per layer. This is the baseline the split must beat. |
| M5 | Incremental off | `CARGO_INCREMENTAL=0`, separate target dir: M1, then M4 for `ui` and `store` | Settles the prior spec's open question. Also record `du -sh` of both target dirs. |
| M6 | Cranelift dev backend | `rustup component add rustc-codegen-cranelift-preview --toolchain nightly`, then `RUSTUP_TOOLCHAIN=nightly CARGO_UNSTABLE_CODEGEN_BACKEND=true CARGO_PROFILE_DEV_CODEGEN_BACKEND=cranelift cargo build` (M1 + M4 `ui`/`store`) | Codegen share. Whether every dependency builds (ring has asm; failures count as a result). Developer opt-in only, never CI or release. |
| M7 | Front end vs codegen vs link | Nightly: `touch src/lib.rs; cargo rustc --lib -- -Ztime-passes`, and `touch tests/ui/main.rs; cargo rustc --profile test --test ui -- -Ztime-passes` | The `type_check`, `MIR_borrow_checking`, `expand_crate`, `codegen_crate`/`LLVM_passes` and `link_binary` lines. `link_binary` on the `ui` test binary is the test-binary link time. Times 11 gives the cost of relinking all area binaries. |
| M8 | Macro volume | Nightly: `cargo rustc --lib -- -Zmacro-stats` | The lines generated by `async_trait`, serde, askama, rmcp and clap. Tells whether the 516-method `Store` trait is a hotspot. |
| M9 | Linker (Linux only) | Rust ≥ 1.90 already links `x86_64-unknown-linux-gnu` with `rust-lld`. Compare M7's `link_binary` with `RUSTFLAGS="-C link-arg=-fuse-ld=mold"`, in a separate target dir. macOS: the default ld-prime; nothing to try. | Whether a linker change is worth documenting. |
| M10 | Parallel front end | Nightly: `RUSTFLAGS="-Zthreads=8"` M1 + M4 `ui` | The single-crate alternative to splitting. |
| M11 | Monomorphization | `cargo llvm-lines --lib \| head -40` (after the other steps; it is a full build) | The largest generic instantiations (axum router, `Store` futures, serde). |

Script entry points: `scripts/dev/build-timings.sh cold`, `edits`, `incr-off`, `cranelift`,
`passes` (M7 + M8), or `all`. M9–M11 are manual one-liners, listed above.

**Decision rule, after Phase 2:**

- If M7 shows link time above about 30 % of the `ui` edit → all-tests loop, do step C
  (per-crate tests) together with the split.
- If M10 or M6 alone cuts the `ui`/`service` edit loop by about 40 % or more, document it as
  a developer opt-in first. Then reconsider whether step B is still worth its cost.
- After step B, rerun M4 on the split. Accept the split if the `ui` and `service` edit →
  binary loops each drop by 30 % or more, and M1/M2 regress by no more than 10 %.
