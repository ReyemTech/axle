# Delivery engine, step 6 of 8 (DE 6/8): the GitHub onboarding CLI. Implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An owner connects Axle to GitHub from the terminal: `axl github app create`
registers a GitHub App through the manifest flow and stores its secrets on the server,
`axl github token [--merge]` stores a fine-grained token the server has checked against
every project repo, and `axl github status` shows, per repo, which credential reads and
writes and what it lacks.

**Architecture:** The server gets owner-only admin routes under `/v1/admin/github`
(`src/http/forge_admin.rs`) over `ForgeCredentialService` (DE 2/8). A new owner grant
purpose, `github`, opens them, like `host-rename` and `backup` do for theirs; the admin
secret works too. The server does every GitHub call that needs a stored or resolved
credential: token checks (`src/delivery/github/verify.rs`), rate limits and the per-repo
status (`src/service/forge_status.rs`). The CLI (`src/cli/github/`) only talks to Axle,
except for the manifest code exchange (`POST /app-manifests/{code}/conversions`, which
needs no credential) and the browser pages it opens.

**Tech Stack:** Rust 2024, axum (the CLI's loopback callback too), reqwest, clap,
cliclack (styled flow and the hidden prompt), serde_json, `secrecy`.

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md`: §7 "Onboarding
CLI", §6 "Credentials" (what is stored where, write-only secrets), and "Calls made after
the builder review": call 2 (installation binding: the CLI does not bind), call 3 (App
secrets in the DB, sent by `axl github app create`; env overrides), call 8 (App versus
merge token: status shows the write credential per repo, honouring
`delivery.write_credential`) and call 9 (forge-neutral routes: `/v1/forge/github/webhook`
is the App's webhook URL). DE 2/8's plan
(`docs/superpowers/plans/2026-12-09-delivery-engine-2-credentials.md`) defers the admin
store route to this step.

## Global Constraints

- **Secrets:** no route answers with a token, private key, webhook secret or sealed value.
  Credential lists are `ForgeCredentialInfo` fields only. The CLI never takes a token or key
  on argv; it reads a token from a hidden prompt or `--token-stdin`, and the private key
  only from GitHub's conversion answer. `--print` is the only path that writes secrets, to
  stdout.
- **Owner auth:** every `/v1/admin/github*` route sits behind `owner_gate` accepting
  `GrantPurpose::Move` and the new `GrantPurpose::Github` (`"github"`), or
  `X-Axl-Admin-Secret`. Agent tokens get 403. Bearer only, so no CSRF.
- **Scope:** routes act on the request's `AppState` store, which `axl serve` binds to its one
  scope. No scope argument.
- **No real GitHub in tests:** every GitHub URL comes from `AXL_GITHUB_API_URL` (server) or
  the server's `/v1/admin/github` answer (CLI), and tests point it at `GithubStub`. The
  CLI's server URL is injected (`server_url`), its browser is a hook.
- **Non-interactive:** every prompt has a flag (`--token-stdin`, `--no-browser`). Without a
  terminal and without the flag, the command fails with the flag to pass.
- **Styling:** commands select `cli::flow` (intro, spinners, outro on a terminal, plain lines
  otherwise), as `axl db backup` does. Tables use `cli::ui`.
- **No migration:** verified permissions go in the existing
  `forge_credentials.permissions` JSON column.
- **Commits:** conventional, one per task, no attribution. Docs (`docs/cli.md`,
  `docs/delivery.md`, `docs/http-api.md`, `docs/web-ui.md`) change in the same PR.
- **CI line:** `cargo fmt --check` and
  `cargo clippy --all-targets --features pg-tests -- -D warnings`.

## Calls made in this step *(my calls, for the owner to check)*

1. **Owner auth is an owner grant of purpose `github`** (or the admin secret), not an agent
   token: storing a credential that writes to every repo is an owner act, like `axl db
   backup`. The approval page names it.
2. **Storing the first credential into a server whose GitHub source is off needs a
   restart.** `AppState`'s poller, merger and source are fixed at start; changing them live
   is a larger change than this step. The store route answers `"restart": true` and the CLI
   says so. A stored App replacing another, or a token stored while the source is on, takes
   effect without a restart (DE 2/8's `invalidate`).
3. **Token checks run on the server, per project repo**, with the token itself: read probes
   are `GET /repos/{r}`, `/pulls?per_page=1`, `/commits?per_page=1`,
   `/deployments?per_page=1`, `/commits/{default}/check-runs?per_page=1` and
   `/commits/{default}/status`; a 403 names its permission from
   `x-accepted-github-permissions`. A merge token also gets **write probes on PR #0, which
   never exists**: `PUT /repos/{r}/pulls/0/merge` (Contents: write) and
   `PATCH /repos/{r}/pulls/0` (Pull requests: write). 403 names the missing permission;
   404 or 422 proves nothing (GitHub may answer 404 for what the token cannot touch), so
   that permission is reported in `unverified` ("not confirmed"), never as granted
   (local review round 1). Nothing is written. The result is stored in the credential's `permissions` JSON and shown by status.
   A token that fails a check is still stored (the owner may add repos later); the CLI shows
   what it lacks. `GET /user` refusing it still refuses the store (DE 2/8).
4. **`axl github token --print` checks without storing** (`"dry_run": true`) and prints the
   env line (`AXL_GITHUB_TOKEN=…` or `AXL_GITHUB_MERGE_TOKEN=…`).
5. **The repos are every project with a repository** (`list_project_delivery`, `repo` set),
   GitHub polling on or not, so a fresh setup can be checked before polling is turned on.
6. **The webhook URL** in the manifest is `AXL_PUBLIC_URL` (when set) else the server URL the
   CLI uses, plus `/v1/forge/github/webhook`; `--webhook-url` overrides it. A loopback URL is
   sent with `active: false` and a warning, since GitHub cannot reach it.
7. **The manifest carries DE 5/8's install callback** (coordinator note, from PR #263's
   P1 fix): `request_oauth_on_install: true`, `setup_url` and `callback_urls` set to
   `<public URL>/v1/forge/github/install/callback`, `setup_on_update: true`. The
   conversion's `client_id` and `client_secret` go to the server with the App (or are
   printed as `AXL_GITHUB_APP_CLIENT_ID` / `AXL_GITHUB_APP_CLIENT_SECRET`). Until this
   branch is restacked onto #263/#264, the admin route's `store_app_with_oauth` shim stores
   the App only and answers `"oauth_stored": false`, and the CLI warns; after the restack
   its body becomes one call to `ForgeCredentialService::store_app_with_oauth` (done: the
   route answers `"oauth_stored": true` and the CLI's local OAuth file is gone). The store
   route also runs `sync_installations` right after storing the App, and
   `GET /v1/admin/github/status` syncs installations first (15 s cap) when an App exists.
8. **Webhook health shows "not set up"** until DE 5/8 records deliveries; the status JSON
   carries `"webhook": null`.
9. **`axl github revoke <id>`** is added (one line over the revoke route), since status lists
   ids and the routes exist anyway.
10. **The token template URL** is GitHub's fine-grained token form with query parameters:
    `{web}/settings/personal-access-tokens/new?name=…&description=…&expires_in=90` plus one
    `<permission>=<read|write>` per permission, and `target_name=<org>` with `--org`. Read:
    metadata, pull_requests, checks, statuses, contents, deployments (all `read`). Merge:
    metadata `read`, contents `write`, pull_requests `write`, and workflows `write` with
    `--workflows`. These are `docs/delivery.md`'s two tables.
11. **App permissions** (§7): metadata read, contents write, pull_requests write, checks
    read, statuses write, deployments read; workflows write with `--workflows`. Events:
    `pull_request`, `pull_request_review`, `pull_request_review_comment`,
    `pull_request_review_thread`, `check_run`, `check_suite`, `status`, `push`, `release`,
    `deployment`, `deployment_status`.

## Review Focus

1. **A GitHub redirect with a wrong or missing `state`** must not be exchanged: the callback
   answers 400 and the CLI keeps waiting. Pinned by `callback_rejects_wrong_state` (Task 6).
2. **No secret in any answer:** list, status and store answers hold no token, key or
   webhook secret. Pinned by `admin_answers_never_hold_secrets` (Task 3), which stores a
   PAT and an App and greps every answer for their text.
3. **No terminal, no flag:** `axl github token` without a TTY and without `--token-stdin`
   fails with "pass --token-stdin" before it opens anything. Pinned by
   `token_without_tty_needs_flag` (Task 5).
4. **A server without `AXL_SECRET_KEY`:** `app create` without `--print` stops before the
   browser opens, naming the variable; the routes answer 409 `no_secret_key`. Pinned by
   `app_create_needs_secret_key_before_browser` (Task 6) and `store_without_key_is_409`
   (Task 3).
5. **A repo the token cannot see** (404 on `GET /repos/{r}`) reads as "not visible to this
   token" with every permission unknown, not as a missing permission list. Pinned by
   `invisible_repo_is_not_a_missing_permission` (Task 1).

---

### Task 1: Permission sets, web URL and token checks against GitHub

**Files:**
- Modify: `src/delivery/github/permissions.rs` (sets, `missing_from_grants`)
- Create: `src/delivery/github/verify.rs`; `pub mod verify;` in `src/delivery/github/mod.rs`
- Test: `tests/github_verify.rs`

**Interfaces:**
- Produces:
  - `pub const READ_PERMISSIONS: &[(&str, &str)]`, `MERGE_PERMISSIONS`, `APP_PERMISSIONS`,
    `WORKFLOWS: (&str, &str) = ("workflows", "write")`, `APP_EVENTS: &[&str]`.
  - `pub fn missing_from_grants(grants: &serde_json::Value, wanted: &[(&str, &str)]) -> Vec<String>`
    (levels `read < write < admin`; answers `describe("name=level")` words).
  - `pub fn web_url(api_url: &str) -> String` in `verify.rs` (`https://api.github.com` →
    `https://github.com`; `https://ghe/api/v3` → `https://ghe`; other hosts: scheme+host+port).
  - `pub struct RepoCheck { pub repo: String, pub visible: bool, pub missing: Vec<String>, pub error: Option<String> }`
    (Serialize/Deserialize).
  - `pub struct RateLimit { pub limit: u64, pub remaining: u64, pub reset_at: OffsetDateTime }`.
  - `pub struct TokenVerifier` with `new(api_url: String)`,
    `async fn check(&self, token: &SecretToken, repo: &str, purpose: TokenPurpose) -> RepoCheck`,
    `async fn rate_limit(&self, token: &SecretToken) -> Result<RateLimit, CredentialError>`.

- [ ] **Step 1: Write the failing tests** in `tests/github_verify.rs` with `GithubStub`:
  `read_token_all_permissions` (every probe 200 → `missing == []`, `visible`),
  `refused_probe_names_permission` (`/pulls?per_page=1` 403 with
  `x-accepted-github-permissions: pull_requests=read` → `missing == ["Pull requests: read"]`),
  `invisible_repo_is_not_a_missing_permission` (repo 404 → `visible == false`,
  `missing == []`, `error == Some("not visible to this token")`),
  `merge_write_probes` (PUT `/pulls/0/merge` 403 `contents=write` → `["Contents: write"]`;
  PATCH `/pulls/0` 404 → accepted), `rate_limit_reads_core`
  (`/rate_limit` → 5000/4999/reset). Unit tests in `permissions.rs`:
  `missing_from_grants_levels` (`{"contents":"write"}` satisfies `contents=read`;
  `{"contents":"read"}` misses `contents=write` → `"Contents: write"`), and in `verify.rs`
  `web_url_from_api_url`.
- [ ] **Step 2: Run** `cargo test --test github_verify` and
  `cargo test --lib github::permissions github::verify`. Expected: FAIL (no module).
- [ ] **Step 3: Implement** `verify.rs`: one `reqwest::Client` (no redirects,
  `REQUEST_TIMEOUT`), bearer header marked sensitive, `X-GitHub-Api-Version: 2022-11-28`.
  Probes in the order of call 3; read the default branch from `GET /repos/{r}`. A transport
  error sets `error` to its kind, never the URL.
- [ ] **Step 4: Run** the same commands. Expected: PASS.
- [ ] **Step 5: Commit** `feat: check a GitHub token's permissions per repo and read its rate limit`.

### Task 2: Service: check, store with verified permissions, per-repo status

**Files:**
- Modify: `src/service/forge_credentials.rs` (`check_pat`, `store_pat` takes `permissions`)
- Create: `src/service/forge_status.rs`; `pub mod forge_status;` in `src/service/mod.rs`
- Test: `tests/forge_credentials_service.rs`, `tests/forge_status.rs`

**Interfaces:**
- Consumes: Task 1's `TokenVerifier`, `RepoCheck`, `missing_from_grants`, sets.
- Produces:
  - `pub struct TokenCheck { pub login: String, pub expires_at: Option<OffsetDateTime>, pub repos: Vec<RepoCheck> }`
  - `ForgeCredentialService::check_pat(&self, purpose, token: &SecretString, repos: &[String]) -> Result<TokenCheck, ForgeCredentialError>`
    (`GET /user` first: `Rejected` on 401; needs no secret key).
  - `store_pat(&self, purpose, token, by, permissions: Option<serde_json::Value>)`; the JSON
    is `{"checked_at": rfc3339, "repos": [RepoCheck…]}`.
  - `pub async fn project_repos(store: &dyn Store) -> Result<Vec<String>, StoreError>`
    (sorted, deduped, lowercased `owner/name`).
  - `pub struct GithubStatus { info: GithubInfo, credentials: Vec<CredentialView>, installations: Vec<InstallationView>, repos: Vec<RepoStatus> }`
    and `RepoStatus { repo, read: LaneStatus, write: LaneStatus, rate_limit: Option<RateLimit>, rate_limit_error: Option<String>, webhook: Option<serde_json::Value>, last_observed_at: Option<OffsetDateTime> }`,
    `LaneStatus { source: Option<String> /* label */, credential: Option<String> /* describe */, missing: Option<Vec<String>> /* None = unknown */, error: Option<String> }`.
    All `Serialize + Deserialize` (the CLI reads them back).
  - `pub async fn status(svc: &ForgeCredentialService, config: &ServerConfig, source_on: bool) -> Result<GithubStatus, ForgeCredentialError>`
    and `pub async fn info(resolver: Option<&CredentialResolver>, config: &ServerConfig, source_on: bool) -> GithubInfo`
    with `GithubInfo { host, api_url, web_url, webhook_url: Option<String>, secret_key: bool, source_on: bool, app: Option<AppInfo{app_id, from}>, binding: Option<String> }`.

- [ ] **Step 1: Write the failing tests:** `check_pat_reports_each_repo` (two repos, one
  missing Checks), `check_pat_needs_no_key`, `store_pat_keeps_verified_permissions` (the
  stored info's `permissions.repos[0].repo`), and in `tests/forge_status.rs`
  (`store_matrix!` is not needed: no new store method; SQLite fixture):
  `status_names_read_and_write_per_repo` (App covering `acme/web` → read and write
  `app:installation/7`; `acme/api` → stored read token, no write),
  `status_app_missing_from_installation_grants` (installation permissions
  `{"contents":"read","metadata":"read","pull_requests":"write"}` → write lane missing
  `Contents: write`), `status_pat_missing_from_check`, `status_env_permissions_unknown`
  (`missing == None`), `status_rate_limit_per_credential` (one `/rate_limit` request for two
  repos on the same token), `status_webhook_not_set_up` (`webhook == None`),
  `status_last_observed_from_snapshots`.
- [ ] **Step 2: Run** `cargo test --test forge_credentials_service --test forge_status`. Expected: FAIL.
- [ ] **Step 3: Implement.** Status resolves `source_for(repo, Read|Merge)`; a
  `CredentialError` becomes `error` (its `Display`). Missing: App → the covering
  installation's `permissions` against `READ_PERMISSIONS` / `MERGE_PERMISSIONS`; stored PAT →
  the stored check for that repo (absent: `["not checked for this repo"]` is not a
  permission, so `missing: None` plus `error: "not checked …; run axl github token again"`);
  env → `None`. Rate limit: resolve the read token once per source label. Last observed:
  max `taken_at` of `repo_pr_snapshots`.
- [ ] **Step 4: Run** the same command. Expected: PASS.
- [ ] **Step 5: Commit** `feat: forge credential checks and per-repo GitHub status in the service`.

### Task 3: Admin routes under `/v1/admin/github`

**Files:**
- Create: `src/http/forge_admin.rs`; merge its routes in `src/http/admin.rs::routes`
- Modify: `src/http/admin.rs` (`GrantPurpose::Github`, `require_github_owner`),
  `src/ui/move_grant.rs`, `templates/move_grant.html` (the `github` approval copy)
- Test: `tests/github_admin.rs`

**Interfaces:**
- Consumes: Task 2's service functions.
- Produces (JSON over HTTP; the CLI's contract):
  - `GET /v1/admin/github` → `GithubInfo`.
  - `GET /v1/admin/github/status` → `GithubStatus` (syncs installations first, 15 s cap,
    when an App exists).
  - `GET /v1/admin/github/credentials` → `{"credentials": [CredentialView]}`.
  - `POST /v1/admin/github/tokens` `{purpose: "read"|"merge", token, dry_run?: bool}` →
    `{"check": TokenCheck, "credential": CredentialView | null, "restart": bool}`.
  - `POST /v1/admin/github/app` `{app_id, private_key, webhook_secret?}` →
    `{"credential": CredentialView, "installations": n | null, "restart": bool}`.
  - `DELETE /v1/admin/github/credentials/{id}` → `{"revoked": true}`, 404 when unknown or
    revoked already.
  - Errors: `{"error": class, "detail": text}`; 409 `no_secret_key` / `no_credentials`,
    422 `invalid_credential` / `app_key_invalid` / `app_auth_failed`, 502 for GitHub
    transport classes, 400 for a bad body.

- [ ] **Step 1: Write the failing tests** against an in-process server (`cli_hosts.rs`
  pattern) with `AXL_ADMIN_SECRET`, `AXL_SECRET_KEY` and `AXL_GITHUB_API_URL` = stub:
  `routes_need_owner` (no auth 401, agent token 403, `github` grant 200, `backup` grant
  401), `store_token_checks_and_stores`, `dry_run_stores_nothing`,
  `store_without_key_is_409`, `store_app_then_status_shows_it`,
  `revoke_twice_is_404`, `admin_answers_never_hold_secrets`,
  `first_credential_says_restart` (source off at start → `restart: true`; with an env read
  token → `false`).
- [ ] **Step 2: Run** `cargo test --test github_admin`. Expected: FAIL.
- [ ] **Step 3: Implement** the routes; each builds a `ForgeCredentialService` from
  `state.store`, `state.clock` and `state.credentials` (409 `no_credentials` with "set
  AXL_SECRET_KEY on the server" when `None`). `created_by` is `"owner"`. `restart` is
  `state.github.is_none()`. Body limit 64 KiB.
- [ ] **Step 4: Run** `cargo test --test github_admin` and `cargo test --test ui move_grant`. Expected: PASS.
- [ ] **Step 5: Commit** `feat: owner admin routes to store, check, revoke and inspect GitHub credentials`.

### Task 4: `axl github status` and `axl github revoke`

**Files:**
- Create: `src/cli/github/mod.rs` (args, `GithubEnv`, `GithubHooks`, `SystemGithubHooks`,
  the owner client), `src/cli/github/status.rs`; `pub mod github;` in `src/cli/mod.rs`
- Modify: `src/main.rs` (`Command::Github { command: GithubCommand }`)
- Test: `tests/cli_github.rs`

**Interfaces:**
- Consumes: Task 3's routes; `cli::host::{owner_credential_for, GrantAsk, Credential, server_error}`
  (`owner_credential_for` takes a `HostEnv`; this task generalises it to take
  `out: &mut dyn Write, hooks: &dyn HostHooks` so the GitHub env can call it).
- Produces:
  - `pub trait GithubHooks: HostHooks { fn open_url(&self, url: &str, no_browser: bool); fn terminal(&self) -> bool; fn read_secret(&self, question: &str) -> io::Result<String>; fn read_stdin(&self) -> io::Result<String>; fn callback_wait(&self) -> Duration { 10 min } }`
  - `pub struct GithubEnv<'a> { pub home: PathBuf, pub server_url: Option<String>, pub out: &'a mut dyn Write, pub hooks: &'a dyn GithubHooks }`
  - `pub struct OwnerClient` with `connect(env, no_browser) -> Result<Self, ClientError>`,
    `get(path)`, `post(path, body)`, `delete(path)` → `Result<Value, ClientError>`.
  - `pub async fn status(env, StatusArgs { json: bool, no_browser: bool }) -> Result<GithubStatus, ClientError>`;
    `pub fn render_status(s: &GithubStatus, color: bool, width: usize) -> String`.
  - `pub async fn revoke(env, id: Uuid, no_browser: bool) -> Result<(), ClientError>`.

- [ ] **Step 1: Write the failing tests:** `status_table_names_sources` (rendered text has
  `acme/web`, `app:installation/7`, "Webhook: not set up", the missing permission words),
  `status_json_round_trips` (`--json` prints JSON that parses back to `GithubStatus`),
  `status_without_owner_auth_fails_clearly`, `revoke_prints_done`; and in `main.rs` tests
  `github_commands_parse` (`axl github app create --org acme --print`, `axl github token
  --merge --token-stdin`, `axl github status --json`).
- [ ] **Step 2: Run** `cargo test --test cli_github` and `cargo test --bin axl github`. Expected: FAIL.
- [ ] **Step 3: Implement.** The table lists, per repo: Read (credential), Write
  (credential), Missing (words or "unknown"), Rate limit (`4999/5000, resets 10:00`),
  Webhook, Last observed; then credentials (id, kind, purpose, `…last4`, status) and
  installations. Colour only decorates words.
- [ ] **Step 4: Run** the same commands. Expected: PASS.
- [ ] **Step 5: Commit** `feat: axl github status and revoke`.

### Task 5: `axl github token [--merge]`

**Files:**
- Create: `src/cli/github/token.rs`
- Modify: `src/main.rs`
- Test: `tests/cli_github.rs`

**Interfaces:**
- Produces:
  - `pub fn token_template_url(web_url: &str, merge: bool, workflows: bool, org: Option<&str>) -> String`
  - `pub struct TokenArgs { merge, workflows, org: Option<String>, token_stdin, print, no_browser }`
  - `pub async fn token(env, TokenArgs) -> Result<TokenOutcome, ClientError>` with
    `TokenOutcome { stored: bool, restart: bool, repos: Vec<RepoCheck> }`.

- [ ] **Step 1: Write the failing tests:** `template_url_read` (contains
  `/settings/personal-access-tokens/new?`, `name=Axle+read`, `pull_requests=read`,
  `checks=read`, no `=write`), `template_url_merge_workflows_org`
  (`contents=write`, `pull_requests=write`, `workflows=write`, `target_name=acme`),
  `token_without_tty_needs_flag`, `token_stdin_stores_and_reports` (stored, the CLI prints
  the missing permission per repo), `token_print_checks_and_prints_env_line`
  (`AXL_GITHUB_MERGE_TOKEN=ghp_…` on stdout, nothing stored), `token_rejected_names_it`.
- [ ] **Step 2: Run** `cargo test --test cli_github token`. Expected: FAIL.
- [ ] **Step 3: Implement:** owner credential first, then `GET /v1/admin/github` for
  `web_url`, open the template URL, read the token (hidden prompt or stdin, trimmed, empty
  refused), `POST /v1/admin/github/tokens`.
- [ ] **Step 4: Run** the same command. Expected: PASS.
- [ ] **Step 5: Commit** `feat: axl github token stores a checked fine-grained token`.

### Task 6: `axl github app create [--org ORG]`

**Files:**
- Create: `src/cli/github/app.rs`
- Modify: `src/main.rs`
- Test: `tests/cli_github.rs`

**Interfaces:**
- Produces:
  - `pub fn manifest(name: &str, home_url: &str, webhook_url: &str, webhook_active: bool, redirect_url: &str, workflows: bool) -> serde_json::Value`
  - `pub fn new_app_url(web_url: &str, org: Option<&str>, state: &str) -> String`
    (`{web}/settings/apps/new?state=…` or `{web}/organizations/{org}/settings/apps/new?state=…`)
  - `pub struct Callback` (loopback server): `async fn start(form: impl FnOnce(&str /* redirect */, &str /* state */) -> String) -> Result<Callback, ClientError>`,
    `url() -> String`, `state() -> &str`, `async fn code(self, wait: Duration) -> Result<String, ClientError>`.
  - `pub struct AppCreateArgs { org, name: Option<String>, webhook_url: Option<String>, workflows, print, no_browser }`
  - `pub async fn app_create(env, AppCreateArgs) -> Result<AppCreateOutcome, ClientError>`,
    `AppCreateOutcome { app_id: String, slug: String, stored: bool, install_url: String }`.

- [ ] **Step 1: Write the failing tests:** `manifest_has_permissions_and_events`
  (`default_permissions` equals `APP_PERMISSIONS`, `hook_attributes.url` ends with
  `/v1/forge/github/webhook`, `redirect_url` is the callback), `new_app_url_org`,
  `callback_rejects_wrong_state`, `app_create_stores_and_opens_install` (the test hook plays
  the browser: GETs the loopback page, reads `state`, calls the callback with
  `code=abc`; the stub answers `POST /app-manifests/abc/conversions` with `id`, `slug`,
  `pem` (`test_pem()`), `webhook_secret`, `html_url`; the server stores the App; the last
  opened URL is `{html_url}/installations/new`), `app_create_print_writes_env_lines`
  (`AXL_GITHUB_APP_ID=…`, the PEM, `AXL_GITHUB_WEBHOOK_SECRET=…`; nothing stored),
  `app_create_needs_secret_key_before_browser`.
- [ ] **Step 2: Run** `cargo test --test cli_github app_create manifest callback`. Expected: FAIL.
- [ ] **Step 3: Implement.** The loopback page is a form that POSTs `manifest` to the new-App
  URL, submitted by a one-line script, with a visible button for no-JS browsers. `state` is
  32 random hex. The callback answers 400 for a wrong or missing state and keeps waiting;
  the right one answers a "return to your terminal" page. The conversion request has no
  auth and 30 s timeout; non-2xx → "GitHub refused the manifest code (HTTP n); run axl
  github app create again". Then `POST /v1/admin/github/app` unless `--print`, then open
  `{html_url}/installations/new`.
- [ ] **Step 4: Run** the same command. Expected: PASS.
- [ ] **Step 5: Commit** `feat: axl github app create registers a GitHub App from a manifest`.

### Task 7: Docs

**Files:** `docs/cli.md` (the four commands and flags), `docs/delivery.md` ("Onboarding with
an App" and "with a token", replacing "comes in a later release"), `docs/http-api.md` (the
admin routes), `docs/web-ui.md` (the `github` grant on the approval page).

- [ ] **Step 1:** write them; `grep -n "later release" docs/delivery.md` returns nothing.
- [ ] **Step 2: Commit** `docs: GitHub onboarding commands and admin routes`.
