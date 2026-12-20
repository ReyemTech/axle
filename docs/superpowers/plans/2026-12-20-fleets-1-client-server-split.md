# Fleets phase 1: client/server split, implementation plan

**Spec:** [`../specs/2026-12-11-fleets-design.md`](../specs/2026-12-11-fleets-design.md),
"### 1. Client/server split", "## Rollout phases" item 1, and the first bullet of "For the
builder". Phase 1 ships **no fleet code**.

**Goal:** the `axle-mcp` library compiles without its server half, a thin `axl` binary built
that way runs every client command and forwards every server command to `axl-server`, and
the release ships `axl-server` next to `axl` without any existing deployment noticing (G7).

**Owner constraints:** one release that is mostly the split, cut in a quiet window; Docker
`axl serve`, Helm, Homebrew, the shell installer, launchd/systemd units and
`kubectl exec … axl token create` keep working unchanged; few PRs, each leaving `main`
releasable.

## 1. The audit (2026-12-20, `origin/main` at 05acc3672)

Method: added a `server` feature, put `#[cfg(feature = "server")]` on the server modules in
`src/lib.rs` (`store service http ui delivery events mcp embed archive metrics health
settings supervise config schedule`) and ran
`cargo check --lib --no-default-features`; then grepped `use crate::` / `axle::` paths and
direct `sqlx`/`axum`/`askama` uses in the client side. The experiment was reverted.

**Result: 95 compile errors in 37 client files, about 73 distinct server items**, plus two
client files that use `sqlx` directly and the server commands in `src/main.rs`. The spec's
list was a subset; the tree has grown since 2026-12-11.

### 1.1 Couplings and where each goes

"Move" means: the item's definition moves into `src/shared/<file>.rs`, and the old module
keeps a `pub use crate::shared::…` re-export, so server code, tests and parallel branches keep
their paths. Only the moved bodies change hands.

| Client user | Server item today | Action |
|---|---|---|
| `bridge/mod.rs`, `bridge/receiver.rs`, `client/api.rs`, `cli/check.rs`, `cli/login.rs`, `hook/mod.rs`, `hook/instructions.rs` | `mcp::{SESSION_HEADER, HARNESS_HEADER, HOST_HEADER, PROJECT_HEADER, FOLDER_HEADER, UNKNOWN, INSTRUCTIONS, HUMAN_FRAME, defuse, invisible, ERROR_CODE_META, SESSION_TOKEN_MISMATCH, error_code}` | Move to `shared/protocol.rs` (pure consts and text functions). |
| `bridge/mod.rs` (`tools/list` offline) | `mcp::AxleMcp::tool_definitions()` (rmcp `tool_router`, needs every service) | Generated data: `src/shared/catalog.json`, read by `shared::catalog::tools() -> Vec<rmcp::model::Tool>` (`include_str!` + serde). See 1.3. |
| `bridge/mod.rs`, `client/api.rs`, `version.rs`, `cli/engine.rs` | `http::scope::{SCOPE_HEADER, DEFAULT_SCOPE}` | Move to `shared/protocol.rs`. |
| `cli/host.rs`, `cli/db.rs`, `cli/engine.rs`, `cli/move_cmd.rs`, `cli/github/mod.rs` | `http::admin::{SECRET_HEADER, not_empty_text}` | Move to `shared/protocol.rs`. |
| `cli/report.rs` | `http::delivery::DELIVERY_HEADER`, `delivery::signal::{ReportBody, ReportKind}`, `delivery::seal::sign` | Header to `shared/protocol.rs`; the two signal types (and `tag_matches` if they need it) to `shared/signal.rs`; `sign` (pure HMAC) to `shared/seal.rs`. |
| `cli/db.rs` (remote backup) | `http::backup::{PrivateDir, SHA… header}` | Move `PrivateDir` and the header const to `shared/backup.rs`. |
| `cli/db.rs` (local backup) | `sqlx`, `config::sqlite_url_file`, `store::BACKUP_USE_PG_DUMP` | **Server-only**: local mode (`DATABASE_URL` set) is gated and forwarded (section 3). |
| `bridge/project.rs`, `bridge/mod.rs`, `hook/mod.rs` | `service::identity::{PROJECT_KEY_MAX, NAME_MAX, LOCAL_PREFIX, check_label}` | Move to `shared/labels.rs`. |
| `bridge/drivers/tmux.rs` | `service::wake::IDLE_SETTLE` | Move to `shared/protocol.rs`. |
| `bridge/wake.rs`, `hook/mod.rs` | `service::handoff::text` (whole file, uses only `domain`) | Move the file to `shared/handoff_text.rs`. |
| `hook/instructions.rs`, `hook/mod.rs` | `service::context::{Context, MAX_COMPOSED, rev}` | Move the struct, const and `rev` to `shared/context.rs`; `compose` (uses `settings`) stays. |
| `hook/usage_warning.rs`, `hook/mod.rs`, `bridge/mod.rs` | `service::autonomy::limits::{UsageWarningSnapshot, UsageWarningWindow, WindowKind}` | Move the three types to `shared/limits.rs`. |
| `hook/mod.rs` | `service::delegations::{BRIEF_MAX, AGENT_TOOLS, cut_bytes}`, `service::guardrails::short`, `service::knowledge::SUMMARY_TOP` | Move to `shared/text.rs` (consts and two tiny functions). |
| `cli/host.rs` | `service::hosts::machine_name` | Move to `shared/labels.rs` (it already calls `bridge::sanitize_label`). |
| `cli/check.rs` | `service::specs::{MAX_REPORTED, NAME_MAX, TEXT_MAX}` | Move to `shared/text.rs`. |
| `check/ask.rs` | `service::review_local::Reviewer` | Move the enum to `shared/review.rs`. |
| `cli/install.rs` (local server) | `service::auth::AuthService`, `store::sqlite::SqliteStore` | **Server-only**: the thin build mints the local token by running `axl-server token create` (section 3). |
| `cli/github/{status,token,sync,repos,app}.rs` | view types `service::forge_status::{GithubInfo, GithubStatus, LaneStatus, RepoStatus, CredentialView, WEBHOOK_PATH}`, `forge_credentials::{TokenCheck, CHECK_CONCURRENCY}`, `forge_projects::AccountReconcile`, `github_app_sync::AppSyncReport`, `delivery::github::verify::RepoCheck`, `delivery::github::client::REQUEST_TIMEOUT`, `delivery::github::permissions` (whole file, no deps) | Move the serde view types and consts to `shared/forge.rs`, `permissions.rs` to `shared/github_permissions.rs`. The services that fill them stay. The GitHub CLI is an HTTP client end to end; `github app create` needs `axum` (local callback listener), not the database, so it stays in the thin `axl`. |
| `hook/push.rs` | `delivery::hunks` (whole file, no deps) | Move to `shared/hunks.rs`. |
| `domain.rs` | `delivery::links::{is_github_key, repo_of_key}` (whole file, no deps) | Move to `shared/links.rs`. |
| `domain.rs` | `store::{TaskSize, TaskRequirements}` | Move the two types into `domain.rs` (they are domain types); `store::tasks` re-exports. |
| `hook/guard.rs` | `store::{StackCandidate, stack_advice}` (`store/reservations.rs`, 1249 lines, uses `delivery`) | Move the struct and the pure function to `shared/stack.rs`. |
| `usage/{collect,prices,limits}.rs`, `usage/parsers/*`, `statusline.rs`, `bridge/adapters/codex.rs` | `store::{UsageCounts, Priced, Pricer, LimitSource, LimitWindow}` | `store/usage.rs` and `store/limits.rs` only use `domain`: move both files to `shared/` whole. |
| `bridge/models.rs`, `bridge/wake.rs`, `bridge/mod.rs`, `bridge/adapters/codex.rs` | `store::{ReportedModel, MAX_REPORTED_MODELS}` | `store/models.rs` has no deps: move whole. |
| `cli/move_cmd.rs` | `archive::{Line, Manifest, MAX_LINE, FORMAT, FORMAT_VERSION}` | Move the line format (and `ArchiveRow`, a JSON map alias) to `shared/archive_format.rs`; `ChannelSink`, readers and the store side stay. `axl move` is an HTTP client on both ends: there is no "server half" to forward. |
| `src/main.rs` (`login`) | `ui::connect::login_command` (a one-line `format!`) | Move to `shared/labels.rs`. |
| `hook/hermes.rs` | `sqlx` (read-only query of Hermes' own `state.db`) | **Owner question** (section 11). Default in this plan: the thin build keeps `sqlx` with the `sqlite` feature only. |
| `bridge/mod.rs` | `axum::http::{HeaderName, HeaderValue, StatusCode}` | Use `reqwest::header::{HeaderName, HeaderValue}` and `reqwest::StatusCode` (same `http` crate types). |

Not a coupling, despite the spec: `events` is never used by the client side.

### 1.2 Module list behind the feature

One feature, **`server`**, default on. The client half is what compiles without it; there is
no `client` feature (see decision D1).

| Always compiled (client and shared) | `#[cfg(feature = "server")]` |
|---|---|
| `shared` (new), `bridge`, `hook`, `cli` (except the gated items below), `client`, `install`, `daemon`, `usage`, `check`, `statusline`, `latest_release`, `version`, `domain`, `session_mode`, `clock` | `store`, `service`, `http`, `ui`, `delivery`, `events`, `mcp`, `embed`, `archive`, `metrics`, `health`, `settings`, `supervise`, `config`, `schedule`; inside `cli`: `db::local`, the local-server branch of `install::connect_local`; inside `usage`: nothing |

`src/main.rs` gates the bodies of `serve`, `migrate`, `token`, `usage`, `stats`,
`scope_named` and the local branch of `db backup`. The clap `Command` enum stays identical in
both builds, so `--help`, `axl man` and `man/` do not change.

Dependencies that become `optional` and enabled by `server`: `askama`, `prometheus-client`,
`pulldown-cmark`, `tower-http`, `tower-layer`, `tower-service`, `unicode-normalization`,
`serde_urlencoded`, `schemars`, `chacha20poly1305`, and `sqlx`'s `postgres`, `migrate` and
`macros` features (`sqlx` itself stays for Hermes unless the owner says otherwise). The
builder drops a dependency from this list if the thin build still needs it; the compile says
so at once. `rmcp`'s server-only features (`macros`, `transport-streamable-http-server`) stay
on in phase 1: small, and not worth a second feature list.

### 1.3 The offline catalog

`src/shared/catalog.json` is `serde_json::to_string_pretty(&AxleMcp::tool_definitions())`,
committed. `tests/mcp_catalog.rs` (area `misc`) fails when it differs from the live router,
with "run `AXL_BLESS=1 cargo test --test misc mcp_catalog::`", which rewrites it, the same
pattern as `tests/cli_man.rs` for `man/`. The bridge calls `shared::catalog::tools()` in
both builds, so the full `axl` answers exactly what the thin one does. `tests/bridge.rs`
keeps comparing against `AxleMcp::tool_definitions()`.

## 2. Cargo layout

- Root `Cargo.toml` gains a workspace: `[workspace] members = [".", "crates/axl"]` and
  `[workspace.package] version = "0.2.15"`; `axle-mcp` takes `version.workspace = true`.
  With a root package and no `default-members`, `cargo build`/`test`/`clippy` at the root
  still build only `axle-mcp`, so every command in `AGENTS.md` is unchanged.
- `[features] default = ["server"]`, `server = ["dep:askama", …, "sqlx/postgres",
  "sqlx/migrate", "sqlx/macros"]`, `pg-tests = []` unchanged.
- `crates/axl/Cargo.toml`: package `axl`, `version.workspace = true`, `publish = false`,
  `axle-mcp = { path = "../..", default-features = false }`, the same `clap`/`tokio`/`time`
  the main needs, `[features] server = ["axle-mcp/server"]` (off; declared so
  `cfg(feature = "server")` in the shared `main.rs` passes `unexpected_cfgs`), and
  `[[bin]] name = "axl-thin" path = "../../src/main.rs"`. Sharing the file keeps one CLI
  definition; `#[command(name = "axl")]` is already explicit.
- Why `axl-thin` and not `axl`: two packages emitting `target/<profile>/axl` overwrite each
  other in a shared target directory (the owner's build slots, CI's smoke artifact), and the
  next `cargo test` may run the wrong binary. Nothing installs it as `axl-thin`: the Docker
  image copies it to `/usr/local/bin/axl`. When the thin binary becomes the default
  install (a later phase), it is renamed together with a target-dir rule.
- `src/main.rs` uses `version = axle::version::VERSION` in its `#[command]` so the thin
  package reports the library's version (also true today).
- `axl-server` in the full package is a **dist bin alias**, not a second `[[bin]]`:
  `[package.metadata.dist] bin-aliases = { axl = ["axl-server"] }`. The full `axl` already
  serves in process, so `axl-server` is the same binary under the name the thin one looks
  for; no second 40 MB link, no doubled archive. Fallback if dist 0.34's Homebrew or shell
  installer ignores aliases: `[[bin]] name = "axl-server" path = "src/bin/axl-server.rs"`
  containing `include!("../main.rs");`.

## 3. Forwarding (thin build only)

New `src/cli/forward.rs`, always compiled (its unit tests run in the full build):

- `pub fn server_path(exe: &Path, path_env: Option<&OsStr>) -> Option<PathBuf>`: `axl-server`
  next to the canonical `exe`, else the first executable `axl-server` on `PATH`
  (`std::env::split_paths`, as `bridge/opencode_api.rs::find_on_path` does).
- `pub fn exec_server() -> !`: if `AXL_FORWARDED` is set, refuse ("axl-server at P is not a
  server build; it forwarded back to itself") so a mis-installed `axl-server` that is itself
  thin cannot loop; otherwise set `AXL_FORWARDED=1` and Unix-`exec` the path with
  `std::env::args_os().skip(1)` and the inherited environment (`CommandExt::exec`, as
  `bridge/reexec.rs` does). Same PID, signals, stdio, so launchd/systemd units, Docker's
  PID 1 and `kubectl exec` behave as before.
- Not found: exit **2** with
  `axl: \`axl <cmd>\` runs in axl-server, which is not next to <exe> or on PATH. Install it with: <command>`,
  where `<command>` is `upgrade::detect(...)`'s method: Homebrew `brew install
  reyemtech/tap/axle`, the shell installer line, `cargo install axle-mcp --locked`, or the
  Docker image for an unknown method. Exec failure: exit 2, `axl: running <path> failed: <e>`.

Forwarded in the thin build (whole command line, global `--server/--scope` included):
`serve`, `migrate`, `token *`, `usage *`, `stats *`, and `db backup` **when `DATABASE_URL` is
set** (local mode; remote mode stays an HTTP client). `axl install` against the local
service mints its token with `axl-server token create --label "<host> (local)"`
(`DATABASE_URL=sqlite://<db_path>`, stdout captured), using the same `server_path`; its
error names the install command as above. Everything else runs in the thin binary.

## 4. Shipping

Phase 1 keeps the **full** `axl` as what Homebrew, the shell installer, `cargo install` and
`cargo binstall` deliver, and adds `axl-server` beside it. Reason: every released `axl
upgrade` hard-codes `axle-mcp-installer.sh`, the `axle-mcp` receipt and the `axle` formula
(`src/cli/upgrade.rs`), and a server host that upgrades to a thin `axl` without
`axl-server` would stop serving. The thin binary ships in the Docker image (where forwarding
is exercised for real) and as a release archive. Making it the installed default is a later
phase's decision (owner question 2).

| Channel | Change |
|---|---|
| `dist-workspace.toml` | `precise-builds = true` (dist builds each package with its own `--package`, so feature unification cannot pull `server` into the thin build). |
| `crates/axl` dist metadata | `[package.metadata.dist] dist = true` (dist skips `publish = false` packages otherwise), `installers = []` (no formula, no installer). Result: `axl-<target>.tar.xz` holding `axl-thin`, with its own SBOM, attestation and checksum. |
| `axle-mcp` dist metadata | `bin-aliases = { axl = ["axl-server"] }`. Archive name, installer name, receipt, formula `axle`: unchanged. |
| `release.yml` | Run `dist plan` and `dist generate --check` locally; if regeneration changes it, re-apply the hand edits listed in `dist-workspace.toml`. Expect no change: the matrix comes from the plan. |
| Homebrew | Formula `axle` gains the `axl-server` alias (dist). `scripts/release/brew-post-install.sh` unchanged; `tests/brew_formula.rs` fixture regenerated from `dist build --artifacts=global` output to cover the alias. |
| Shell installer | Same archive; installs the alias. |
| `axl upgrade` | No change for full builds: the alias is the same file, so upgrading `axl` upgrades `axl-server`. Thin builds (Docker only) detect `Unknown` as today. |
| `docker.yml` | Download both `axle-mcp-<t>.tar.xz` and `axl-<t>.tar.xz`; `bin/<arch>/axl` = `axl-thin`, `bin/<arch>/axl-server` = the full `axl`. |
| `Dockerfile.release` | `COPY bin/${TARGETARCH}/axl` and `bin/${TARGETARCH}/axl-server`; `ENTRYPOINT ["axl"]`, `CMD ["serve", "--bind", "0.0.0.0:7420"]` unchanged. |
| `Dockerfile` (source build) | Builder builds `-p axle-mcp --bin axl` and `-p axl`; installs `axl-thin` as `axl`, full `axl` as `axl-server`. The `smoke` stage copies `target/debug/axl-thin` → `axl` and `target/debug/axl` → `axl-server`. |
| Helm | No change. `axl migrate` (init container) and `axl serve` forward. `bash tests/helm.sh` must stay green. |
| crates.io | Only `axle-mcp` publishes (`crates.yml` runs `cargo publish --locked` at the root, which picks the root package). Check `cargo publish --dry-run` resolves `version.workspace`. `axl` is `publish = false`; no new crate name to claim. |
| release-plz | `release-plz.toml`: `[[package]] name = "axl"`, `release = false`, `changelog_update = false`, `git_tag_enable = false`. The workspace version bump carries `axl` along (it inherits), so dist's unified `v{version}` tag finds both apps. Verify with `release-plz update` on a scratch branch before merging PR 1. |
| cargo-binstall | Unchanged (`axle-mcp-{target}.tar.xz`). |

## 5. CI

New job `thin` in `.github/workflows/ci.yml` (runs when Rust files change, like `lint`):

```sh
cargo check -p axl --all-targets --locked
cargo clippy -p axle-mcp --no-default-features --lib -- -D warnings   # cfg'd-out imports
cargo clippy -p axl --all-targets -- -D warnings
cargo test -p axl --locked
! cargo tree -p axl -e normal --prefix none | grep -E '^(sqlx-postgres|sqlx-macros|askama|prometheus-client) '
```

The last line is the spec's "no sqlx" assertion, narrowed to `sqlx-postgres`/`sqlx-macros`
while Hermes keeps `sqlx`+`sqlite` (becomes `^sqlx ` if the owner drops Hermes' sqlx). The
`msrv` job adds `cargo check -p axl --locked`. `build-tests`/`test-inline` also build
`-p axl` and upload `target/debug/axl-thin` in the `smoke-binary` artifact. `just lint` gains
the two clippy lines; `AGENTS.md`'s command block gains the `-p axl` check and test lines.

## 6. Tests

- `src/cli/forward.rs` unit tests: lookup order (adjacent beats `PATH`; non-executable
  skipped), the not-found message per install method, the `AXL_FORWARDED` loop guard.
- `crates/axl/tests/forward.rs` (uses `tests/common/fake_bin.rs` through
  `#[path = "../../../tests/common/fake_bin.rs"]`): copy `CARGO_BIN_EXE_axl-thin` into a
  temp dir as `axl`, `fake_bin` an `axl-server` there that writes `$$`, `"$@"` and
  `$AXL_FORWARDED` next to itself; then
  1. `axl --scope s serve --bind 127.0.0.1:0`: the fake got exactly those args and its `$$`
     equals the spawned child's PID (proves `exec`, not spawn);
  2. `axl token create --label x` and `axl migrate` forward the same way;
  3. with no adjacent fake but one on `PATH`, it is found;
  4. with none: exit 2, stderr names `axl-server` and an install command;
  5. `axl status` (a client command) never runs the fake;
  6. `DATABASE_URL=… axl db backup p` forwards; without `DATABASE_URL` it does not.
- `tests/mcp_catalog.rs`: the committed catalog matches the router (1.3).
- `tests/smoke.sh`: after the existing `docker exec … axl token create` (now forwarded),
  assert `docker exec "$NAME" axl-server --version` equals `axl --version`. The rest of
  smoke and `tests/helm.sh` are the G7 proof as the spec says.
- Full suite as usual: the default build is unchanged, so the existing tests are the
  regression check for every moved item.

## 7. Docs

Same PR as the change they describe:

- PR 1: `docs/architecture.md` (one package → workspace, `server` feature, `shared`, the
  boundary rule "client code never imports a `cfg(server)` module"), `docs/embedding.md`
  (`default-features = false` gives the client library only), `AGENTS.md` (thin commands,
  where shared items live, "a new client→server import fails the `thin` job").
- PR 2: `docs/getting-started.md` (`axl-server` is installed beside `axl`), `docs/cli.md`
  (which commands run in `axl-server`; forwarding and its error), `docs/configuration.md` and
  `docs/troubleshooting.md` (the "needs axl-server" error), `docs/releasing.md` (two dist
  apps, precise builds, workspace version, release-plz `axl` entry, the alias fallback),
  `docs/security.md` (the second archive's attestation and SBOM), `README.md` install table
  if it lists binaries.

## 8. PR breakdown

Two PRs; the release is cut after PR 2.

1. **`refactor: split axle-mcp into client and server halves`** (`feat/axl-4d64648d-…`):
   `src/shared/` and the moves of 1.1 with re-exports, the `server` feature and optional
   deps, `cfg` gates, `src/cli/forward.rs`, the catalog file and its test, the workspace
   with `crates/axl` (`dist = false` for now, so nothing new ships), release-plz
   `[[package]]` entry, the `thin` CI job and `just lint`, developer docs. Releasable: the
   default build is byte-for-byte the same CLI; the release is unchanged apart from the
   version inheritance. Mostly mechanical moves; lands in the quiet window because it
   touches `src/hook/mod.rs`, `src/bridge/mod.rs` and `src/main.rs`, the hottest files.
2. **`feat: ship axl-server and a thin axl in the Docker image`**: dist (`precise-builds`,
   `dist = true` + `installers = []` for `axl`, the `axl-server` alias), `docker.yml`,
   `Dockerfile`, `Dockerfile.release`, CI smoke artifact, `tests/smoke.sh`, brew fixture,
   user docs. Releasable: smoke and Helm tests run on the image it builds; a failed dist
   plan blocks the PR, not a tag.

Optional split if review wants smaller pieces: PR 1a "moves to `shared` with re-exports"
(no features) and PR 1b "feature, gates, thin crate, forwarding". Not recommended: 1a alone
proves nothing and doubles the rebase cost on hot files.

## 9. Order of work inside PR 1

1. `src/shared/mod.rs` and each move of 1.1, one area per commit, re-export left behind;
   `cargo check --all-targets` after each.
2. Catalog JSON, `shared::catalog`, bridge switched to it, `tests/mcp_catalog.rs`.
3. Workspace, `[workspace.package]`, `crates/axl` skeleton; `release-plz update` dry run.
4. `server` feature, optional deps, `cfg` on modules in `lib.rs`; iterate
   `cargo check -p axl` until clean (gate `main.rs` arms and the two local-mode paths).
5. `forward.rs`, its unit tests, `crates/axl/tests/forward.rs`.
6. CI `thin` job, `just lint`, `AGENTS.md`, `docs/architecture.md`, `docs/embedding.md`.
7. Full SQLite suite, `cargo test -p axl`, `just lint`, targeted pg run for nothing
   (no store behaviour changes).

## 10. Risks

| Risk | Mitigation |
|---|---|
| dist with two apps and `precise-builds` compiles the library twice per target: slower releases on the self-hosted macmini. | Measure on PR 2's `dist build` dry run; acceptable if under ~1.5x. |
| dist 0.34 Homebrew or installer ignores `bin-aliases`. | Check the generated formula and installer in `dist build --artifacts=global`; fall back to the `src/bin/axl-server.rs` bin (section 2). |
| release-plz mishandles an inherited version with a `release = false` member (no bump, or a second tag). | Dry run in PR 1 before merge; fallback is a CI check that both manifests share the version and a hand bump in the release PR. |
| Hidden couplings past the first error wave (type errors appear once imports resolve). | Step 4 iterates to a clean `cargo check -p axl`; the audit table is the expected bulk, not a promise of completeness. |
| `cfg`'d code rots (unused imports, dead branches) without anyone noticing. | The `thin` job lints the no-default library and the thin binary on every PR. |
| A future client-side change imports a server item and breaks the thin build late. | Same job fails on the PR; `AGENTS.md` says where shared items go. |
| Shared target dir runs the wrong `axl`. | Thin bin is `axl-thin`; no output collision. |
| Moves conflict with open PRs on `hook/mod.rs`, `bridge/mod.rs`, `main.rs`. | Re-exports keep paths; land PR 1 in the quiet window, rebase the queue after. |
| Forward loop through a thin `axl-server`. | `AXL_FORWARDED` guard, tested. |
| Docker image grows by the thin binary (~10-20 MB). | Accepted; it is what proves forwarding in production. |

## 11. Questions only the owner can answer

1. **Hermes and `sqlx` in the thin `axl`.** `src/hook/hermes.rs` reads Hermes' own SQLite
   `state.db` with `sqlx` to find a session's working directory. Options: (a) keep `sqlx`
   with only `sqlite` in the thin build, and assert no `sqlx-postgres`/`sqlx-macros`/`askama`
   (this plan's default); (b) drop `sqlx` from the thin build and Hermes support with it
   (thin `axl` hooks for Hermes fail closed); (c) shell out to the `sqlite3` CLI (not on
   every Linux). Recommended: (a).
2. **Installed default stays the full `axl` in phase 1.** The spec says Homebrew and the
   shell installer install the thin `axl` plus `axl-server`. Released `axl upgrade` binaries
   are pinned to `axle-mcp-installer.sh` and the `axle` formula, so this plan keeps those
   delivering the full `axl` (plus the `axl-server` alias) and ships the thin binary in
   Docker and as an archive. Flipping the installed default waits for the phase that needs
   it (nodes). Confirm, or accept that shell-installer server hosts must install
   `axl-server` by hand after upgrading.

## 12. Author's decisions

- **D1. One feature, `server`, default on**; no `client` feature. Nothing builds without the
  client half (the CLI needs it), so `server` implies it, and only two configurations
  exist to test.
- **D2. Move with re-exports**, never rename call sites, so server code, tests and parallel
  branches keep compiling.
- **D3. The offline catalog is a committed JSON file** with a staleness test, like `man/`,
  not a `build.rs` step (a build script cannot run the router without building the server).
- **D4. `github app create`, `move` and remote `db backup` stay in the thin `axl`**: the
  audit shows they are HTTP clients; the spec listed them as server commands from an older
  reading. Forwarded: `serve`, `migrate`, `token`, `usage`, `stats`, local `db backup`, and
  the local-server token mint in `install`.
- **D5. `axl-server` is the full binary under a dist alias**, not a separate server-only
  CLI; forwarding passes the command line unchanged, so it must accept the full CLI anyway.
- **D6. The thin binary's cargo name is `axl-thin`** in phase 1 (no target-dir collision);
  installed as `axl` in Docker.
- **D7. The thin package is `publish = false`**; crates.io keeps one crate, `axle-mcp`, whose
  `cargo install` still gives the full `axl`.
- **D8. Installers keep the full `axl`** in phase 1 (pending owner question 2).
- **D9. `rmcp`'s server features stay on** in the thin build; trimming them is not worth a
  feature list now.
- **D10. Two PRs**, workspace and release-plz changes in the first so it alone proves `main`
  still releases.
