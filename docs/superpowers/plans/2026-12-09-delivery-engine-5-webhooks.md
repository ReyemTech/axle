# Delivery engine, step 5 of 8 (DE 5/8): webhooks. Implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Forge webhooks feed the shadow engine. `POST /v1/forge/{forge}/webhook` checks
GitHub's `X-Hub-Signature-256`, turns each event into neutral hints, and the engine resolves
those hints to PRs and enqueues them per scope. Webhook health is recorded and shown, and the
engine's reconcile slows to `AXL_ENGINE_RECONCILE_SECS` once webhooks are healthy. The
install callback binds an App installation to the scope a signed `state` names.

**Architecture:** The GitHub adapter (`delivery::engine::github::webhook`) verifies a
signature and parses a body into a neutral `WebhookDelivery` (`delivery::engine::webhook`).
It never touches the store. The HTTP handler (`http::forge`) authenticates the delivery,
picks the target scopes (this scope, or an embedder's `ForgeScopes`), and in each scope
checks the installation binding, dedupes on `X-GitHub-Delivery`, and hands the hints to
`delivery::engine::hints`, which resolves heads and branches to PRs from `pr_snapshots`
and enqueues `Nudge` work. A new store area, `webhooks`, holds the dedupe log and daily
health buckets in two scoped tables. `service::forge_webhooks` summarises health, picks
the reconcile interval and prunes. The old poller is not touched; the handler wakes only the
engine.

**Tech Stack:** Rust 2024, axum, sqlx 0.9 (SQLite and Postgres), `hmac` and `sha2` (already
direct dependencies), askama.

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md`: §0 (`parse_webhook`,
per-forge signature scheme), §1 "Webhooks" and "Reconcile", §6 (`AXL_GITHUB_WEBHOOK_SECRET`,
`forge_accounts` refreshed from webhooks), §9 (webhook delivery health), §10, and "Calls made
after the builder review": call 1 (one URL, a deployment-level router, one item per scope),
call 2 (signed install `state`, unbound installations stay unbound), call 3 (env overrides
the stored webhook secret), call 7 (retention), call 9 (forge-neutral route and names) and
call 10 (neutral hints; the adapter never touches the store).

## Global Constraints

- **Store methods** follow the AGENTS.md recipe: the trait methods go in `src/store/mod.rs`
  under `// ---- forge webhooks (`store::webhooks`) ----`; shared types in
  `src/store/webhooks.rs` (`mod webhooks; pub use webhooks::*;`); bodies in
  `src/store/{sqlite,postgres}/webhooks.rs`; one-line delegates in each backend's `mod.rs`,
  in `src/store/metered.rs` (timed) and in `tests/common/pausing_store.rs`.
- **Store tests:** `store_matrix!` in `tests/store_webhooks.rs`, and `pg_scope_matrix!`
  isolation tests in `tests/store_isolation/webhooks.rs`.
- **Migration:** `202612100110_forge_webhooks.sql`, the same name in `migrations/sqlite/`
  and `migrations/postgres/`. Scoped tables (`scope_id NOT NULL`, the two SQLite triggers;
  on Postgres `DEFAULT axl_current_scope()`, `ENABLE` + `FORCE ROW LEVEL SECURITY`, the
  `axl_scope` policy, an index led by `scope_id`). No foreign keys. `PURGE_ORDER` 53 → 55.
- **Time** comes from `Clock`, passed in. Never `now()` in SQL.
- **Forge-neutral names (call 9):** route `/v1/forge/{forge}/webhook`, tables
  `forge_webhook_*`, columns `forge, host, source`. GitHub words stay under
  `src/delivery/engine/github/` and `src/delivery/github/`.
- **Secrets:** no webhook secret, signature or body text in any log, error or answer. A
  failed check answers `401` with no detail.
- **The old poller is untouched.** The handler never calls `PollerHandle::nudge` (which
  wakes the old poller too). It calls the new `PollerHandle::wake_engine`.
- **Docs in the same change:** `docs/delivery.md`, `docs/configuration.md`,
  `docs/security.md`, `docs/web-ui.md`, `docs/architecture.md`.
- **CI line:** `cargo fmt --check` and
  `cargo clippy --all-targets --features pg-tests -- -D warnings`.

## Calls (mine, for the owner to check)

1. **Two secrets, chosen by the URL.** `POST /v1/forge/github/webhook` verifies with the App's
   webhook secret (`AXL_GITHUB_WEBHOOK_SECRET`, else the stored App row's). A repository
   webhook adds `?hook=<hook id>` and verifies with that project's existing delivery-webhook
   secret (sealed under `AXL_SECRET_KEY`, created on **Projects → Delivery → Webhook**). There
   is no third secret to manage, and the hook id routes a hosted request to its scope the
   same way `/hooks/delivery/{hook_id}` already does (`scope_of_key`). A hook-authenticated
   delivery only feeds the hook's own project's repository.
2. **Order of checks and answers:** unknown forge `404`; no secret for this route (no App
   secret, or webhooks off, or unknown hook) `404`; body over `FORGE_HOOK_BODY_MAX` (2 MiB)
   `413`; over `FORGE_HOOK_PER_MINUTE` (600 a minute per App or hook) `429`; missing or bad
   signature `401` (recorded `bad_signature`); a missing `X-GitHub-Event` or a body that does
   not parse `400` (recorded `parse`); then per scope: a duplicate `X-GitHub-Delivery` `200
   {"outcome":"duplicate"}`, an unbound installation `202 {"outcome":"unbound"}`, an unknown
   or uninteresting event `202 {"outcome":"ignored"}`, else `202
   {"outcome":"accepted","enqueued":N}`. 413 and 429 are not recorded: they come before the
   signature, so recording them would let anyone write rows.
3. **Dedupe only after the signature.** `X-GitHub-Delivery` is claimed in
   `forge_webhook_deliveries` per scope after verification, so a forged request cannot burn
   a real delivery's id. A delivery whose processing is refused as `unbound` claims nothing,
   so GitHub's **Redeliver** works once the installation is bound.
   *(Review fix, P2.)* The claim is `processing` (with `claimed_at`) until the work is
   queued, then `done` (`Store::finish_webhook_delivery`). A redelivery that finds a
   `processing` claim older than `WEBHOOK_CLAIM_STALE` (2 min) takes it over and processes
   it again (queueing is an idempotent nudge); `done`, or a fresher claim, is a duplicate.
   So a crash or store failure between claim and enqueue no longer loses the delivery.
4. **Binding.** With `Binding::Auto` (`axl serve`, one scope) every installation of the App
   is this scope's. With `Binding::SignedState` a delivery's installation must have a
   `forge_accounts` row in the scope with status other than `removed`; otherwise its hints
   are dropped and counted `unbound`. Installation events in Auto mode always sync (that is
   how a new installation gets bound); in SignedState mode they sync only scopes that hold
   the installation.
5. **Hosted routing (call 1).** `AppState` gains `forge_scopes: Option<Arc<dyn
   ForgeScopes>>`. An embedder implements `for_installation(forge, host, external_id) ->
   Vec<AppState>` from its own index (call 1: the index is the embedder's) and `scope(id) ->
   Option<AppState>` for the install callback. Without it the receiving scope is the only
   target. The receiving scope verifies the signature; each target scope applies its own
   binding, dedupe, health record and enqueue. When no target takes it, the receiving scope
   records `unbound`.
6. **Hints → work.** `Pr(n)` enqueues PR `n`. `Head(sha)` enqueues every stored PR of the
   repo whose head is `sha`, `Branch(b)` every stored open PR whose source or target branch
   is `b`; either enqueues the repo item when nothing matches (it reads every open PR).
   `Releases` enqueues the repo item (which covers releases and deployments). All as
   `WorkReason::Nudge`, deduped by the queue. Only repositories the reconcile reads
   (`queue::qualifying_repos`) are enqueued; any other repository is `ignored`. When the
   shadow engine is not running, nothing is enqueued (`enqueued: 0`); verification, dedupe
   and health still run, so webhooks can be set up before the engine is switched on.
7. **Events mapped (GitHub):** `pull_request`, `pull_request_review`,
   `pull_request_review_comment`, `pull_request_review_thread` → `Pr`; `issue_comment` on a
   PR → `Pr`; `check_suite`, `check_run` → `Head` plus `Pr` for each PR GitHub lists;
   `status` → `Head`; `push` to `refs/heads/b` → `Branch(b)` (+ `Head(after)` unless the
   branch was deleted), to a tag → `Releases`; `release`, `create` of a tag,
   `deployment_status` → `Releases`; `installation`, `installation_repositories` →
   installation sync; `ping` and everything else → `ignored`.
8. **Installation sync runs inline,** bounded by `INSTALL_SYNC_TIMEOUT` (8 s, under
   GitHub's 10 s), through `ForgeCredentialService::sync_installations`. A failure or timeout
   is logged as `axl: GitHub App: sync: <class>: <message>`; the delivery still answers
   `202` (the hourly refresh retries).
9. **Health is stored cheaply:** one row per (forge, host, source, UTC day) with a counter
   per outcome and the last event, last verified time and last failure. `source` is the
   installation id, `hook:<project id>`, or `''` for a delivery whose signature did not
   check (its claimed installation is not trusted, so it cannot fan rows out). Rows older
   than `AXL_ENGINE_LOG_RETENTION_DAYS` are pruned hourly with the dedupe log (`0` keeps
   them), by a loop `axl serve` starts whether or not the shadow is on.
10. **"Healthy"** (per scope and forge): a verified delivery (accepted, ignored, duplicate
    or unbound) arrived within `WEBHOOK_HEALTHY_WINDOW` (24 h), and no `bad_signature` or
    `parse` failure is newer than the latest verified delivery. GitHub sends `ping` on
    setup and the App's events are frequent on any active repo, so a working setup is
    healthy within minutes; a rotated secret that GitHub does not have turns it unhealthy
    at the next delivery. A flood of forged requests can only make it unhealthy, which only
    makes reconcile faster (bounded by the shadow's 20 % budget share).
11. **Reconcile interval:** healthy → `AXL_ENGINE_RECONCILE_SECS` (default 600 s); not
    healthy → `min(AXL_ENGINE_RECONCILE_SECS, AXL_GITHUB_POLL_SECS)` (default 90 s, the old
    poller's own interval, and the spec's "90 s without them"). The shadow loop reads the
    summary after each reconcile to schedule the next.
12. **Install callback** `GET /v1/forge/{forge}/install/callback?installation_id=&state=`
    (the App's **Setup URL**; a browser redirect, so no bearer). Auto mode: a valid or absent
    `state` → `sync_installations`; a bad one → `400`. SignedState mode: `state` must verify
    (`install_state::verify`) → the named scope's state (`ForgeScopes::scope`, or this
    scope when there is no router and the state names it) → `bind_installation`. Answers a
    short text page; failures name the reason (`malformed`, `bad signature`, `expired`,
    unknown scope) without echoing input. Without `AXL_SECRET_KEY` a SignedState server
    answers `404`.
12a. *(Review fix, P1.)* **The callback proves who installed.** In SignedState mode a valid
    state is not enough: it names the scope that started an install, not the installation.
    The App must request user authorization during installation, so GitHub adds `code`; the
    callback exchanges it (`POST <github>/login/oauth/access_token` with the App's OAuth
    client ID and secret) for a user-to-server token and binds only when
    `GET /user/installations` (all pages) lists `installation_id`. Missing or refused code,
    an unlisted id, or no OAuth client → `403` plain text, nothing bound, the code and token
    never logged. The OAuth client is stored sealed with the App
    (`ForgeCredentialService::store_app_with_oauth`, `AppSecrets::oauth`), with env
    overrides `AXL_GITHUB_APP_CLIENT_ID`/`AXL_GITHUB_APP_CLIENT_SECRET`. Auto mode is
    unchanged: every installation is the one scope's, so a substituted id gains nothing.
    **Note for DE 6/8 (the App manifest, built on a sibling branch; no manifest exists on
    this branch):** set `request_oauth_on_install: true`, `setup_url` to
    `<AXL_PUBLIC_URL>/v1/forge/github/install/callback`, keep `setup_on_update` as wanted,
    and pass the conversion's `client_id` and `client_secret` to `store_app_with_oauth`
    (or print them as `AXL_GITHUB_APP_CLIENT_ID`/`_SECRET` for operators who keep secrets
    outside Axle).
13. **UI:** a "GitHub webhooks" block at the top of **Projects**, shown when the server has
    a GitHub credential resolver or any health row: one row per source for the last 24 h
    with "last delivery 3 min ago (pull_request)", counts in words ("120 accepted · 2 bad
    signature · 0 unbound · 0 parse errors"), a state word ("healthy" / "not healthy:
    …"), and "Reconcile every 10 min" or "every 90 s (webhooks not healthy)". Words carry
    every state; the warn chip only repeats them.

## Review Focus

1. **A forged request must not block or poison a real one:** a bad-signature request with a
   real delivery id leaves the id unclaimed, writes only a `''`-source row, and the real
   delivery with that id is then accepted. Pinned by `forged_delivery_does_not_claim_the_id`
   (Task 5).
2. **A hosted scope must not take another scope's installation:** in SignedState mode, a
   delivery from an installation bound elsewhere enqueues nothing here and counts
   `unbound`; after binding, a redelivery is accepted. Pinned by
   `unbound_installation_is_dropped_and_counted` and `redelivery_after_binding_is_accepted`
   (Task 5).
3. **The old poller is not woken:** an accepted delivery leaves `take_engine_nudges` empty
   and the old poller's nudge set empty. Pinned by `accepted_delivery_wakes_only_the_engine`
   (Task 5).
4. **A repo no project tracks is not read:** a valid delivery for an untracked repository
   enqueues nothing (`ignored`). Pinned by `untracked_repo_is_ignored` (Task 3).
5. **A body that is valid JSON but the wrong shape** (a `pull_request` event without
   `number`, a `push` without `ref`) is a `parse` failure, not a panic or an accepted no-op.
   Pinned by `wrong_shape_is_parse_error` (Task 2).

---

## File map

| File | Responsibility |
|---|---|
| `migrations/{sqlite,postgres}/202612100110_forge_webhooks.sql` | `forge_webhook_deliveries`, `forge_webhook_health` |
| `src/store/webhooks.rs` | `WebhookOutcome`, `WebhookRecord`, `WebhookHealthRow` |
| `src/store/{sqlite,postgres}/webhooks.rs` | Dedupe claim, health upsert, health read, prune |
| `src/delivery/engine/webhook.rs` | Neutral `WebhookHint`, `WebhookDelivery`, `WebhookError` |
| `src/delivery/engine/github/webhook.rs` | `verify_signature`, `parse` (GitHub events → neutral) |
| `src/delivery/engine/hints.rs` | `enqueue_hints`: hints → PR work per scope |
| `src/service/forge_webhooks.rs` | `WebhookSummary`, `summarize`, `reconcile_interval`, `prune_once`, `run_prune` |
| `src/http/forge.rs` | The webhook and install-callback routes, `ForgeScopes`, per-scope apply |
| `src/delivery/engine/shadow.rs` | Reconcile interval from webhook health |
| `src/delivery/github/poller.rs` | `PollerHandle::wake_engine` (handle only) |
| `src/ui/admin.rs`, `templates/projects.html`, `static/app.css` | The "GitHub webhooks" block |

---

### Task 1: Migration and the `webhooks` store area

**Files:**
- Create: both migrations, `src/store/webhooks.rs`, `src/store/{sqlite,postgres}/webhooks.rs`, `tests/store_webhooks.rs`, `tests/store_isolation/webhooks.rs`
- Modify: `src/store/mod.rs`, both backend `mod.rs`, `src/store/metered.rs`, `tests/common/pausing_store.rs`, `src/store/scopes.rs` (53 → 55), `src/store/archive.rs` (two `Skipped`: "operational log, not task history (call 7)"), `tests/store_scope.rs`, `tests/pg_rls.rs` (53 → 55), `tests/store_archive.rs` if it lists skipped tables, `tests/store_isolation/main.rs`

**Interfaces:**
- Tables:
  - `forge_webhook_deliveries (scope_id, forge, host, delivery_id, received_at,
    PRIMARY KEY/UNIQUE (scope_id, forge, host, delivery_id))`, index `(scope_id,
    received_at)`.
  - `forge_webhook_health (scope_id, forge, host, source, day, accepted, ignored, duplicate,
    bad_signature, unbound, parse` (integer counts, default 0)`, last_event NULL,
    last_ok_at NULL, last_failure_at NULL, last_failure_reason NULL, updated_at,
    UNIQUE (scope_id, forge, host, source, day))`. `day` is `TEXT 'YYYY-MM-DD'` on SQLite and
    `date` on Postgres.
- Produces:
  ```rust
  pub enum WebhookOutcome { Accepted, Ignored, Duplicate, BadSignature, Unbound, Parse }
  impl WebhookOutcome { pub fn as_str(self) -> &'static str; // "accepted" … "parse"
                        pub fn verified(self) -> bool }     // not BadSignature / Parse
  pub struct WebhookRecord<'a> { pub forge: &'a str, pub host: &'a str, pub source: &'a str,
      pub event: Option<&'a str>, pub outcome: WebhookOutcome, pub now: OffsetDateTime }
  #[derive(Debug, Clone, PartialEq)]
  pub struct WebhookHealthRow { pub forge: String, pub host: String, pub source: String,
      pub day: time::Date, pub accepted: i64, pub ignored: i64, pub duplicate: i64,
      pub bad_signature: i64, pub unbound: i64, pub parse: i64,
      pub last_event: Option<String>, pub last_ok_at: Option<OffsetDateTime>,
      pub last_failure_at: Option<OffsetDateTime>, pub last_failure_reason: Option<String>,
      pub updated_at: OffsetDateTime }

  /// Inserts the id; `false` when this scope already holds it (one statement).
  async fn claim_webhook_delivery(&self, forge: &str, host: &str, delivery_id: &str,
      now: OffsetDateTime) -> StoreResult<bool>;
  /// One upsert into the (forge, host, source, UTC day of now) bucket: the outcome's counter
  /// + 1; a verified outcome sets last_ok_at and last_event; a failure sets last_failure_at
  /// and last_failure_reason (the outcome word).
  async fn record_webhook(&self, r: &WebhookRecord<'_>) -> StoreResult<()>;
  /// Buckets of `forge` with day >= since, by source then day.
  async fn webhook_health(&self, forge: &str, since: time::Date) -> StoreResult<Vec<WebhookHealthRow>>;
  /// Deletes up to `batch` delivery rows with received_at < before and up to `batch`
  /// buckets with day < before's UTC day; the total deleted.
  async fn prune_webhook_log(&self, before: OffsetDateTime, batch: u32) -> StoreResult<u64>;
  ```
- [ ] **Step 1: Failing tests** (`store_matrix!`): `claim_delivery_once` (true, then false;
  another host true), `record_counts_by_outcome` (2 accepted + 1 bad_signature on one day
  → one row with those counts, last_ok_at and last_failure_reason "bad_signature"),
  `record_buckets_by_day_and_source`, `health_since_filters_days`,
  `prune_webhook_log_by_age`; catalogue counts 55; `scope_isolation_webhooks`
  (`pg_scope_matrix!`: B neither sees A's rows nor collides on A's delivery id).
- [ ] **Step 2: Run** `cargo test --test store_webhooks --test store_scope --test migrations`. Expected: FAIL (no method / count 53).
- [ ] **Step 3: Write the migrations, types, both backends and delegates.** Each counter
  update is `col = col + CASE WHEN ?outcome = 'word' THEN 1 ELSE 0 END` in one
  `INSERT … ON CONFLICT … DO UPDATE`.
- [ ] **Step 4: Run** the step-2 tests, `--test store_archive --test sqlite_scope_lint`, and with Postgres `--features pg-tests --test store_webhooks --test pg_rls --test store_scope --test store_isolation`. Expected: PASS.
- [ ] **Step 5: Commit** `feat: webhook dedupe and health tables`

### Task 2: GitHub adapter, signature and parse

**Files:**
- Create: `src/delivery/engine/webhook.rs`, `src/delivery/engine/github/webhook.rs`
- Modify: `src/delivery/engine/mod.rs`, `src/delivery/engine/github/mod.rs`, `src/delivery/seal.rs` (`unhex` → `pub(crate)`)
- Test: unit tests in `github/webhook.rs`

**Interfaces:**
- Produces:
  ```rust
  // engine/webhook.rs
  #[derive(Debug, Clone, PartialEq, Eq, Hash)]
  pub enum WebhookHint { Pr(i64), Head(String), Branch(String), Releases }
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum WebhookKind {
      Hints { repo: ForgeRepo, hints: Vec<WebhookHint> },
      Installations,   // installation / installation_repositories: sync
      Ignored,         // ping, unknown or uninteresting events
  }
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct WebhookDelivery { pub event: String, pub installation: Option<String>,
                               pub kind: WebhookKind }
  #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
  pub enum WebhookError { #[error("missing event header")] MissingEvent,
                          #[error("body does not parse: {0}")] Parse(String) }
  // engine/github/webhook.rs
  pub const SIGNATURE_HEADER: &str = "x-hub-signature-256";
  pub const EVENT_HEADER: &str = "x-github-event";
  pub const DELIVERY_HEADER: &str = "x-github-delivery";
  /// `sha256=<hex>` of HMAC-SHA256(secret, body), compared in constant time (`verify_slice`).
  pub fn verify_signature(secret: &[u8], body: &[u8], header: Option<&str>) -> bool;
  /// `host` is the forge host (`github_host(api_url)`); repo paths are lowercased.
  pub fn parse(event: &str, body: &[u8], host: &str) -> Result<WebhookDelivery, WebhookError>;
  ```
- [ ] **Step 1: Failing tests:** `signature_round_trip` (good → true; one changed body byte,
  another secret, missing `sha256=`, odd hex, `None` → false); `pull_request_is_pr_hint`;
  `review_events_are_pr_hints` (review, review comment, review thread);
  `issue_comment_only_on_prs`; `check_run_and_suite_give_head_and_prs`; `status_gives_head`;
  `push_to_branch_and_tag` (deleted branch: no `Head`); `release_create_tag_deployment_status_are_releases`;
  `installation_events_sync`; `ping_and_unknown_are_ignored`; `installation_id_is_read`;
  `wrong_shape_is_parse_error` (`pull_request` without `number`, `push` without `ref`,
  non-JSON).
- [ ] **Step 2: Run** `cargo test --lib engine::github::webhook`. Expected: FAIL.
- [ ] **Step 3: Implement** with small `serde` structs per event (`Option` where GitHub may
  omit, required where the hint needs it).
- [ ] **Step 4: Run** it again. Expected: PASS.
- [ ] **Step 5: Commit** `feat: GitHub webhook signature check and neutral hints`

### Task 3: Engine, hints to work

**Files:**
- Create: `src/delivery/engine/hints.rs`, `tests/engine_hints.rs`
- Modify: `src/delivery/engine/mod.rs`, `src/delivery/github/poller.rs` (`wake_engine`, `engine_listening`)

**Interfaces:**
- Consumes: `WebhookHint` (Task 2), `queue::qualifying_repos`, `Store::repo_pr_snapshots`, `Store::enqueue_engine_work`.
- Produces:
  ```rust
  #[derive(Debug, Default, PartialEq, Eq)]
  pub struct HintReport { pub enqueued: usize, pub tracked: bool }
  /// Nothing (tracked = false) for a repo `qualifying_repos` does not list. Otherwise one
  /// Nudge per resolved PR (deduped), or the repo item where a Head/Branch matched nothing.
  pub async fn enqueue_hints(store: &dyn Store, repo: &ForgeRepo, hints: &[WebhookHint],
      now: OffsetDateTime) -> StoreResult<HintReport>;
  // PollerHandle
  pub fn engine_listening(&self) -> bool;
  /// Wakes the engine's loop only (not the old poller), when it listens.
  pub fn wake_engine(&self);
  ```
- [ ] **Step 1: Failing tests** (`tests/engine_hints.rs`, SQLite, snapshots written with
  `upsert_pr_snapshot`): `pr_hint_enqueues_pr`, `head_hint_resolves_from_snapshots`,
  `branch_hint_matches_source_and_target`, `unmatched_head_enqueues_repo`,
  `releases_enqueue_repo`, `duplicate_hints_enqueue_once`, `untracked_repo_is_ignored`;
  `wake_engine_leaves_poller_nudges_empty` (unit, `poller.rs`).
- [ ] **Step 2: Run** `cargo test --test engine_hints`. Expected: FAIL.
- [ ] **Step 3: Implement.** Branch and head matching read `head_sha`, `state` and the
  snapshot JSON's `/change/source_branch` and `/change/target_branch`.
- [ ] **Step 4: Run** it again. Expected: PASS.
- [ ] **Step 5: Commit** `feat: engine resolves webhook hints to PR work`

### Task 4: Webhook health, reconcile interval and prune

**Files:**
- Create: `src/service/forge_webhooks.rs`
- Modify: `src/service/mod.rs`, `src/delivery/engine/shadow.rs`, `tests/engine_shadow.rs`

**Interfaces:**
- Produces:
  ```rust
  pub const WEBHOOK_HEALTHY_WINDOW: time::Duration = time::Duration::hours(24);
  pub const WEBHOOK_PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);
  #[derive(Debug, Clone, Default, PartialEq)]
  pub struct WebhookSummary { pub healthy: bool, pub last_ok_at: Option<OffsetDateTime>,
      pub last_event: Option<String>, pub last_failure_at: Option<OffsetDateTime>,
      pub last_failure_reason: Option<String>, pub counts: OutcomeCounts }
  #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
  pub struct OutcomeCounts { pub accepted: i64, pub ignored: i64, pub duplicate: i64,
      pub bad_signature: i64, pub unbound: i64, pub parse: i64 }
  /// Call 10 over `rows` (any sources), at `now`.
  pub fn summarize(rows: &[WebhookHealthRow], now: OffsetDateTime) -> WebhookSummary;
  /// Reads the last 2 days of `forge` and summarises them.
  pub async fn summary(store: &dyn Store, forge: &str, now: OffsetDateTime) -> StoreResult<WebhookSummary>;
  /// Call 11.
  pub fn reconcile_interval(configured: Duration, fallback: Duration, healthy: bool) -> Duration;
  /// Batches until a short one; nothing when retention_days is 0.
  pub async fn prune_once(store: &dyn Store, now: OffsetDateTime, retention_days: u32) -> StoreResult<u64>;
  pub async fn run_prune(store: Arc<dyn Store>, clock: Arc<dyn Clock>, retention_days: u32, shutdown: Shutdown);
  ```
  `ShadowEngine` gains `fallback: Duration` (`config.github.poll`) and
  `pub async fn reconcile_every(&self) -> Duration`, read after each reconcile.
- [ ] **Step 1: Failing tests:** `summarize_healthy_recent_ok`, `summarize_stale_is_unhealthy`
  (last ok 25 h ago), `summarize_failure_after_ok_is_unhealthy`,
  `summarize_ok_after_failure_is_healthy`, `unbound_counts_as_verified`,
  `reconcile_interval_by_health` (600/90 → 600 healthy, 90 not; configured 60 → 60 either
  way); `shadow_reconciles_fast_without_webhooks` and `shadow_slows_once_webhooks_healthy`
  (`tests/engine_shadow.rs`, `reconcile_every`); `prune_once_drops_old_webhook_rows`.
- [ ] **Step 2: Run** `cargo test --lib service::forge_webhooks` and `cargo test --test engine_shadow`. Expected: FAIL.
- [ ] **Step 3: Implement**; the loop computes `next_reconcile = now + reconcile_every()`.
- [ ] **Step 4: Run** them again. Expected: PASS.
- [ ] **Step 5: Commit** `feat: webhook health decides the engine's reconcile interval`

### Task 5: The webhook route

**Files:**
- Create: `src/http/forge.rs`, `tests/http_forge_webhook.rs`
- Modify: `src/http/mod.rs` (routes outside the bearer layer, `forge_hook_limit`, `forge_scopes`, `with_forge_scopes`)

**Interfaces:**
- Consumes: Tasks 1–4, `CredentialResolver::{webhook_secret, binding, host}`, `DeliveryService::open_hook`, `ForgeCredentialService::sync_installations`.
- Produces:
  ```rust
  pub const FORGE_HOOK_BODY_MAX: usize = 2 * 1024 * 1024;
  pub const FORGE_HOOK_PER_MINUTE: u32 = 600;
  pub const INSTALL_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
  #[async_trait]
  pub trait ForgeScopes: Send + Sync {
      async fn for_installation(&self, forge: &str, host: &str, external_id: &str) -> Vec<AppState>;
      async fn scope(&self, scope: ScopeId) -> Option<AppState>;
  }
  pub fn routes() -> Router<AppState>;   // webhook + install callback
  // AppState
  pub forge_scopes: Option<Arc<dyn ForgeScopes>>;
  pub forge_hook_limit: Arc<RateLimiter<String>>;
  pub fn with_forge_scopes(self, s: Arc<dyn ForgeScopes>) -> Self;
  ```
- [ ] **Step 1: Failing tests** (router end to end, `GithubStub` for the App, env App with
  `AXL_GITHUB_WEBHOOK_SECRET`): `unknown_forge_is_404`, `no_secret_is_404`,
  `oversize_is_413`, `bad_signature_is_401_and_counted`, `parse_error_is_400_and_counted`,
  `pr_event_enqueues_the_pr` (shadow listening), `engine_off_accepts_without_enqueue`,
  `duplicate_delivery_is_200_duplicate`, `forged_delivery_does_not_claim_the_id`,
  `unknown_event_is_ignored`, `unbound_installation_is_dropped_and_counted` (SignedState),
  `redelivery_after_binding_is_accepted`, `auto_binding_takes_any_installation`,
  `installation_event_syncs` (stub sees `GET /app/installations`),
  `hook_secret_feeds_its_project_only` (`?hook=`), `accepted_delivery_wakes_only_the_engine`,
  `router_fans_out_to_bound_scope` (a test `ForgeScopes` with two SQLite states).
- [ ] **Step 2: Run** `cargo test --test http_forge_webhook`. Expected: FAIL.
- [ ] **Step 3: Implement** the handler in the call-2 order; per target scope: binding
  (call 4), dedupe (call 3), `enqueue_hints` when `poller.engine_listening()`, then
  `wake_engine`, `record_webhook`.
- [ ] **Step 4: Run** it again. Expected: PASS.
- [ ] **Step 5: Commit** `feat: forge webhook endpoint feeds the shadow engine`

### Task 6: The install callback

**Files:**
- Modify: `src/http/forge.rs`, `tests/http_forge_webhook.rs`

**Interfaces:**
- Produces `GET /v1/forge/{forge}/install/callback` (call 12).
- [ ] **Step 1: Failing tests:** `callback_auto_syncs`, `callback_signed_binds_named_scope`
  (account row with binding `state`), `callback_bad_state_is_400` (tampered, expired,
  malformed: account not written), `callback_other_scope_without_router_is_400`,
  `callback_without_key_in_signed_mode_is_404`, `callback_needs_installation_id`.
- [ ] **Step 2: Run** `cargo test --test http_forge_webhook callback`. Expected: FAIL.
- [ ] **Step 3: Implement.** This scope's id for the no-router case comes from
  `AppState::scope_id: Option<ScopeId>` (set by `with_scope_id`; `axl serve` sets it from
  the storage's only scope).
- [ ] **Step 4: Run** it again. Expected: PASS.
- [ ] **Step 5: Commit** `feat: install callback binds an installation from a signed state`

### Task 7: The "GitHub webhooks" block, wiring and docs

**Files:**
- Modify: `src/ui/admin.rs`, `templates/projects.html`, `static/app.css`, `tests/ui/github_source.rs`, `src/main.rs` (start `run_prune`, set `scope_id`, a startup line), `docs/delivery.md`, `docs/configuration.md`, `docs/security.md`, `docs/web-ui.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: `forge_webhooks::summary`, `webhook_health`, `reconcile_interval`.
- [ ] **Step 1: Failing tests:** `webhook_block_hidden_without_github`,
  `webhook_block_shows_counts_and_state` (one accepted and one bad signature → "1 accepted",
  "1 bad signature", "not healthy", "Reconcile every 90 s"), `webhook_block_healthy_words`.
- [ ] **Step 2: Run** `cargo test --test ui github_source`. Expected: FAIL.
- [ ] **Step 3: Implement** the view model (`WebhookBlock { rows, healthy_words, reconcile }`)
  and template; then `main.rs` and the docs.
- [ ] **Step 4: Run** it again, then the full verification list below. Expected: PASS.
- [ ] **Step 5: Commit** `feat: show webhook health on Projects` and `docs: webhook setup`.

## Verification

- `cargo fmt --check`; `cargo clippy --all-targets --features pg-tests -- -D warnings`.
- `cargo test` (SQLite, all binaries).
- With `AXL_TEST_PG_URL`: `cargo test --features pg-tests --test store_webhooks --test store_isolation --test pg_rls --test store_scope --test engine_hints --test engine_shadow --test http_forge_webhook --test ui`.
- Local review: `codex review --base origin/feat/axl-e7219cdc-credentials`, up to 2 rounds.
