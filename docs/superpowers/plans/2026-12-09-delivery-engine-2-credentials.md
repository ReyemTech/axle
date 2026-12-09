# Delivery engine, step 2 of 8 (DE 2/8): credentials. Implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Each GitHub request picks its credential per (scope, repo, purpose) in a fixed
order: a GitHub App installation token, then a stored PAT sealed with `AXL_SECRET_KEY`, then
the env PATs. If the chosen credential fails, the request fails with that
credential's error, named, and the next one is never tried. The engine, the old poller and
**Merge PR** all resolve credentials this way.

**Architecture:** There are two new scoped tables behind a new store area, `forge`.
`forge_accounts` holds App installations bound to a scope (not secret). `forge_credentials`
holds sealed PATs and the App's own secrets. They are sealed with the existing
`delivery::seal` (XChaCha20-Poly1305 under `AXL_SECRET_KEY`, the key that already seals
delivery webhook secrets; owner decision A, 2026-12-09), which gains a `key_id` and
credential AAD. `delivery::install_state` signs the hosted install `state`. On the GitHub side, `github::app` mints installation tokens from an RS256 JWT and
caches them, and `github::resolver::CredentialResolver` implements the existing
`GithubCredentials` seam. That trait gains `resolve` and `source_for`, which return the
token together with a `CredentialSource` that names it. `AppState::new` installs the
resolver in place of `StaticToken`, so the old poller and **Merge PR** use it with no change
at their call sites. The engine's transport keeps one semaphore and one budget per resolved
credential. `service::forge_credentials` stores, revokes and syncs credentials. The
onboarding CLI (DE 6/8) and the webhook and install-callback routes (DE 5/8) will call it;
neither is built here.

**Tech Stack:** Rust 2024, tokio, reqwest, sqlx 0.9 (SQLite and Postgres),
`chacha20poly1305` (the existing seal), `ring` 0.17 for the App's RS256 JWT only
(RSASSA-PKCS1-v1_5 SHA-256; already in `Cargo.lock` through rustls), `base64`, `hmac`,
`sha2`, `secrecy`, `getrandom` (all already direct dependencies).

**Spec:** `docs/superpowers/specs/2026-12-09-delivery-engine-design.md`. This step covers
§6 "Credentials", plus §0 (per-forge credential provider), the parts of §2 about error
classes, and "Calls made after the builder review": call 2 (installation binding), call 3
(App secrets), call 5 (credentials move up to step 2), call 8 (App versus merge token,
`delivery.write_credential`) and call 9 (forge-neutral names, per (forge, host)). The
revised delivery order puts credentials at step 2.

## Global Constraints

- **Store methods:** every new store method exists in both backends with the same
  semantics. Follow the AGENTS.md recipe: the trait method goes in `src/store/mod.rs` under
  a `// ---- forge accounts and credentials (`store::forge`) ----` banner; shared types go
  in `src/store/forge.rs` (`mod forge; pub use forge::*;`); the bodies go in
  `src/store/{sqlite,postgres}/forge.rs`; each backend's `mod.rs` gets a one-line delegate;
  `src/store/metered.rs` gets a one-line timed delegate; `tests/common/pausing_store.rs`
  gets `self.before("name").await; self.inner.name(..).await`.
- **Store tests:** new store behaviour gets a `store_matrix!` test, never a SQLite-only
  one. The scope isolation tests go in `tests/store_isolation/forge.rs` as
  `pg_scope_matrix!`.
- **Guarded SQL and time:** guarded changes are one statement or one transaction whose
  `WHERE` is the rule. On Postgres, `put_forge_credential` takes
  `scope_lock(FORGE_CRED_LOCK)` (`0x6178_6c66`, "axlf"). Time comes from `Clock` and is
  passed in. Never use `now()` in SQL.
- **Migration:** `202612092216_forge_credentials.sql`, with the same name in
  `migrations/sqlite/` and `migrations/postgres/`. Re-stamp it if a later migration merges
  first.
- **Scoped tables:** each new table has `scope_id NOT NULL` and the two SQLite triggers.
  On Postgres it also has `DEFAULT axl_current_scope()`, `ENABLE` and `FORCE ROW LEVEL
  SECURITY`, the `axl_scope` policy, and an index whose first column is `scope_id`. Both
  tables go in `store::PURGE_ORDER` (51 → 53, in the "no scoped table references these"
  group). No foreign keys.
- **Forge-neutral names only (call 9):** tables, columns and store types say `forge`,
  `host`, `external_id` and `kind`. GitHub words stay under `src/delivery/github/`.
- **Secrets:**
  - No token, private key, webhook secret, sealed value or `AXL_SECRET_KEY` appears in any
    `Debug`, `Display`, log line, error, snapshot or API answer.
  - `ForgeCredentialInfo` has no secret field. Only `SealedForgeCredential` carries the
    sealed value, and its `Debug` redacts it.
  - Revoking a credential wipes its sealed value to `''`.
  - Decrypted secrets live in `SecretString` / `SecretToken`.
  - Credential labels are made only from ids, purposes and env variable names.
- **Sealing (owner decision A):**
  - The key is the existing `AXL_SECRET_KEY` (`ServerConfig.secret_key`,
    `delivery::seal::SecretKey`). There is no second key variable, no AES-GCM and no new
    cipher crate.
  - The cipher is the existing XChaCha20-Poly1305 seal: a random 24-byte nonce followed by
    the ciphertext and tag, the same layout `seal::seal` writes for webhook secrets.
    Credentials add AAD (`chacha20poly1305::aead::Payload`).
  - AAD is `axl/forge-credential/v1|{forge}|{host}|{kind}|{purpose}`. It includes no scope
    and no row id, so `axl move` into another scope can still open the row.
  - `key_id` is the first 8 hex digits of `SHA-256("axl secret key id v1" || key)`, so a
    row sealed under another key reports `KeyMismatch` instead of failing to open.
  - The schema is cipher-neutral: one `sealed TEXT` column (standard base64 of
    nonce‖ciphertext, because the archive has no bytes column type) plus `key_id`.
  - Storing a credential is refused when `AXL_SECRET_KEY` is unset.
- **Resolution order, per (repo, purpose) (owner decision):**
  1. The App: an active installation in `forge_accounts` covers the repo. For `Merge`, this
     tier is skipped when `delivery.write_credential` is `pat`.
  2. A stored PAT of that purpose (status `active` or `invalid`).
  3. The env PAT of that purpose (`AXL_GITHUB_TOKEN` for `Read`, `AXL_GITHUB_MERGE_TOKEN`
     for `Merge`).
  4. None.

  A tier is chosen because it is configured and covers the repo. Once a tier is chosen,
  every failure in it (mint refused, row invalid, key missing or different, sealed
  value corrupt) is returned as a `CredentialError`. No lower tier is tried.
- **Timing:**
  - App JWT: `iat = now - 60 s`, `exp = now + 9 min`, `iss = app id`.
  - Installation tokens are cached until `expires_at - 5 min` (`TOKEN_REFRESH_MARGIN`), and
    a cold cache mints only once per installation.
  - Resolver caches (accounts, stored PATs, the write policy) live `RESOLVE_CACHE_TTL =
    60 s`; the App config lives `APP_CACHE_TTL = 5 min`. Every service write clears them.
  - `last_used_at` is written at most every `TOUCH_EVERY = 10 min` per credential.
  - Accounts are refreshed at start and every `ACCOUNTS_REFRESH = 1 h`.
- **Binding (call 2):** `CredentialResolver` defaults to `Binding::SignedState`, which never
  auto-binds. Only `axl serve` sets `Binding::Auto`, and only when storage holds exactly one
  active scope.
- **Env overrides stored (call 3):** `AXL_GITHUB_APP_ID` and `AXL_GITHUB_APP_PRIVATE_KEY`
  (a pair) override the stored `app` row's id and key. `AXL_GITHUB_WEBHOOK_SECRET`
  overrides its webhook secret. Axle calls no Vault or KMS API.
- **Out of scope:** the onboarding CLI and its admin routes (DE 6/8), webhooks and the
  install callback route (DE 5/8), and the review rules that use the bot identity
  (DE 3/8).
- **Commits and docs:** conventional commits. Docs (`docs/configuration.md`,
  `docs/delivery.md`, `docs/security.md`, `docs/architecture.md`,
  `docs/deploy/backup.md`, `docs/web-ui.md`) change in the same PR.
- **CI line:** `cargo fmt --check` and
  `cargo clippy --all-targets --features pg-tests -- -D warnings`.

## Review Focus

1. **The chosen credential fails, and nothing else is tried.** An App mint refused with
   403 returns `InstallationSuspended`. The stub sees no other request, and the env PAT is
   not returned. A stored PAT marked `invalid` returns `Invalid` and never the env PAT.
   Pinned by `failed_app_mint_does_not_fall_back` and
   `invalid_stored_pat_does_not_fall_back_to_env` (Task 7).
2. **An embedder that forgets to choose a binding must not bind every installation into
   every scope.** `AppState::new` leaves the resolver on `SignedState`, and a sync in that
   mode writes no new account. Pinned by `sync_never_auto_binds_in_signed_state_mode`
   (Task 8) and `app_state_defaults_to_signed_state` (Task 10).
3. **A replaced `AXL_SECRET_KEY`, or a restore onto a server with another key.**
   Resolution names the problem as `KeyMismatch { key_id }` (the stored id) instead of
   failing to decrypt silently or falling back to env, and startup does not fail. Pinned by
   `key_mismatch_is_named` (Task 7) and `open_with_other_key_is_key_mismatch` (Task 4).
4. **Concurrency at a cold token cache, and expiry.** Ten concurrent resolves mint one
   token. The token is reused until 5 min before `expires_at`, then minted again. Pinned by
   `concurrent_get_or_mint_mints_once` and `token_cache_reuses_until_margin` (Task 6).
5. **Existing env-only installs behave exactly as before:** same token per purpose, no
   `merger` without a merge token, and no extra request. Pinned by
   `env_only_resolution_unchanged` (Task 7) and `app_state_env_only_unchanged` (Task 10).
   Rendering the task page must not mint a token either: `can_merge` uses `source_for`.
   Pinned by `can_merge_does_not_mint` (Task 10).

---

## File map

| File | Responsibility |
|---|---|
| `migrations/{sqlite,postgres}/202612092216_forge_credentials.sql` | `forge_accounts`, `forge_credentials` |
| `src/store/forge.rs` | Shared types: credential kind, purpose and status; account write and row; `covers` |
| `src/store/{sqlite,postgres}/forge.rs` | Account and credential SQL |
| `src/delivery/seal.rs` | Existing seal, plus `SecretKey::key_id`, `seal_credential`/`open_credential`, `credential_aad` |
| `src/delivery/install_state.rs` | Signed, short-lived install `state` naming a scope |
| `src/delivery/github/credentials.rs` | `CredentialSource`, `Resolved`, named `CredentialError`, trait additions |
| `src/delivery/github/permissions.rs` | `x-accepted-github-permissions` → "Pull requests: write" |
| `src/delivery/github/app.rs` | `AppSecrets`, PEM parsing, JWT, `AppClient`, `TokenCache` |
| `src/delivery/github/resolver.rs` | `CredentialResolver`: order, policy, caches, reports, identity |
| `src/service/forge_credentials.rs` | Store, revoke and list; installation sync and bind; the refresh loop |
| `src/delivery/engine/github/transport.rs` | One lane (semaphore, backoff, budget) per resolved credential |
| `tests/fixtures/github_app_key_{pkcs1,pkcs8,pub}.b64` | A test-only RSA key as base64 DER (no PEM header) |

---

### Task 1: Migration, the two tables (built: `7b13f866`)

**Files:**
- Create: `migrations/sqlite/202612092216_forge_credentials.sql`, `migrations/postgres/202612092216_forge_credentials.sql`
- Modify:
  - `src/store/scopes.rs`: `PURGE_ORDER` length 51 → 53, add both names, and fix the
    "51 scoped tables" comment.
  - `src/store/archive.rs`: two `Exported` specs.
  - `src/store/archive/merge.rs`: two `COLLISIONS` rows and two merge steps in
    `Merger::row`.
  - `tests/store_scope.rs:521` and `tests/pg_rls.rs` (`catalogue_rls_forced`): 51 → 53.
  - `tests/store_archive.rs`: `LATER` gains both names; `seed_store` calls `seed_forge`.
  - `tests/common/archive_seed.rs`: a new `seed_forge` (an account, a current and a
    revoked credential), also called by `seed_all`. It can't go in `seed`, which the
    backfill test runs on a schema from before scopes.
  - `tests/store_archive_merge.rs`: `forge_rows_keep_the_target_slot`.
- Test: `tests/migrations.rs`, `tests/store_scope.rs`, `tests/pg_rls.rs`, `tests/store_archive.rs`, `tests/store_archive_merge.rs`, `tests/sqlite_scope_lint.rs`, `tests/store_isolation` (offboard)

**Interfaces:**
- Produces these columns. On SQLite, ids, text, times and JSON are `TEXT` (with `CHECK
  (json_valid(..))` on the JSON columns), and booleans are `INTEGER`. On Postgres, ids are
  `uuid`, times `timestamptz` and JSON `jsonb`.
  - `forge_accounts`:
    - columns: `scope_id, id PK, forge, host, external_id, account_login, account_kind,
      app_id`;
    - `repo_selection CHECK IN ('all','selected')`;
    - `repositories` (a JSON array of lowercased `owner/name`, `DEFAULT '[]'`),
      `permissions` (a JSON object, `DEFAULT '{}'`), `events` (a JSON array, `DEFAULT
      '[]'`);
    - `status CHECK IN ('active','suspended','removed')`, `binding CHECK IN
      ('auto','state')`;
    - `bound_at, refreshed_at, created_at, updated_at`;
    - `UNIQUE (scope_id, forge, host, external_id)`.
  - `forge_credentials` (cipher-neutral):
    - columns: `scope_id, id PK, forge, host`;
    - `kind CHECK IN ('pat','app')`, `purpose CHECK IN ('read','merge','any')`, and
      `CHECK ((kind = 'app') = (purpose = 'any'))`;
    - `sealed TEXT NOT NULL` (opaque base64), `key_id TEXT NOT NULL`;
    - `last4 NULL, account_login NULL, permissions NULL` (JSON), `expires_at NULL,
      last_used_at NULL`;
    - `status CHECK IN ('active','invalid','revoked')`, `status_reason NULL`, and
      `CHECK (status <> 'revoked' OR sealed = '')`;
    - `created_by, created_at, updated_at`;
    - `CREATE UNIQUE INDEX forge_credentials_current ON forge_credentials (scope_id, forge,
      host, kind, purpose) WHERE status <> 'revoked'` and `CREATE INDEX
      forge_credentials_scope ON forge_credentials (scope_id, created_at)`.
- Archive decisions (spec §6: archives carry the sealed value only):
  - `forge_accounts`: `Export`, key `forge, host, external_id`.
  - `forge_credentials`: `Export`, every column, key `id`, order `created_at, id`.
- Merge import (`axl move --merge`): the target keeps its own installation binding, and
  its current credential for a slot. Each skip records a `KeptTarget` note. A revoked
  source row is history and is imported.

- [x] **Step 1: Update the catalogue tests first**, then run them. Expected: FAIL.
- [x] **Step 2: Write both migration files.**
- [x] **Step 3: Add the two `TableSpec`s, the `COLLISIONS` rows, the merge steps and the
  seed.**
- [x] **Step 4: Run** `cargo test --test migrations --test store_scope --test store_archive --test store_archive_merge --test sqlite_scope_lint`
  and, with Postgres, `cargo test --features pg-tests --test pg_rls --test store_scope --test store_archive --test store_archive_merge --test store_isolation`.
  Expected: PASS.
- [x] **Step 5: Commit** `feat: forge_accounts and forge_credentials tables`

### Task 2: Store, forge credentials (built: `08f14db3`)

**Files:**
- Create: `src/store/forge.rs`, `src/store/sqlite/forge.rs`, `src/store/postgres/forge.rs`, `tests/store_forge.rs`, `tests/store_isolation/forge.rs`
- Modify: `src/store/mod.rs`, `src/store/sqlite/mod.rs`, `src/store/postgres/mod.rs`, `src/store/metered.rs`, `tests/common/pausing_store.rs`, `tests/store_isolation/main.rs` (`mod forge;`)

**Interfaces:**
- Produces in `src/store/forge.rs` (enums have `as_str`, `Display` and `FromStr` with the
  column words):
  ```rust
  pub enum ForgeCredentialKind { Pat, App }                    // "pat" | "app"
  pub enum CredentialPurpose { Read, Merge, Any }              // "read" | "merge" | "any"
  pub enum ForgeCredentialStatus { Active, Invalid, Revoked }
  pub struct NewForgeCredential<'a> { pub forge: &'a str, pub host: &'a str,
      pub kind: ForgeCredentialKind, pub purpose: CredentialPurpose,
      pub sealed: &'a str, pub key_id: &'a str,
      pub last4: Option<&'a str>, pub account_login: Option<&'a str>,
      pub permissions: Option<&'a serde_json::Value>, pub expires_at: Option<OffsetDateTime>,
      pub created_by: &'a str, pub now: OffsetDateTime }        // manual Debug: sealed "***"
  #[derive(Debug, Clone, PartialEq)]
  pub struct ForgeCredentialInfo { pub id: Uuid, pub forge: String, pub host: String,
      pub kind: ForgeCredentialKind, pub purpose: CredentialPurpose, pub key_id: String,
      pub last4: Option<String>, pub account_login: Option<String>,
      pub permissions: Option<serde_json::Value>, pub expires_at: Option<OffsetDateTime>,
      pub last_used_at: Option<OffsetDateTime>, pub status: ForgeCredentialStatus,
      pub status_reason: Option<String>, pub created_by: String,
      pub created_at: OffsetDateTime, pub updated_at: OffsetDateTime }   // no secret field
  #[derive(Clone, PartialEq)]
  pub struct SealedForgeCredential { pub info: ForgeCredentialInfo, pub sealed: String }
      // manual Debug: sealed "***"
  ```
- Trait methods:
  ```rust
  /// One transaction: the current (non-revoked) row of (forge, host, kind, purpose) becomes
  /// revoked with its sealed value wiped, then the new row goes in as active.
  async fn put_forge_credential(&self, c: &NewForgeCredential<'_>) -> StoreResult<ForgeCredentialInfo>;
  /// The current (active or invalid) row, with its sealed value. Internal only.
  async fn forge_credential_sealed(&self, forge: &str, host: &str, kind: ForgeCredentialKind,
      purpose: CredentialPurpose) -> StoreResult<Option<SealedForgeCredential>>;
  /// Every non-revoked row, ordered by forge, host, kind, purpose (the words). No secret.
  async fn list_forge_credentials(&self) -> StoreResult<Vec<ForgeCredentialInfo>>;
  /// Guarded on status <> 'revoked'. Revoked also wipes the sealed value. false when the
  /// guard fails or the id is unknown.
  async fn set_forge_credential_status(&self, id: uuid::Uuid, status: ForgeCredentialStatus,
      reason: Option<&str>, now: OffsetDateTime) -> StoreResult<bool>;
  async fn touch_forge_credential(&self, id: uuid::Uuid, now: OffsetDateTime) -> StoreResult<()>;
  ```
- Tests: `put_credential_round_trips`, `put_credential_replaces_current`,
  `purposes_are_separate`, `invalid_stays_current`, `revoked_is_final`,
  `touch_sets_last_used`, `app_row_requires_purpose_any`, `revoke_wipes_the_sealed_value`
  (raw), and `scope_isolation_forge_credentials`.
- [x] Steps 1–5 done. Commit `feat: encrypted forge credential rows in the store`.

### Task 3: Store, forge accounts (built: `24da48b7`)

**Files:**
- Modify: `src/store/forge.rs`, `src/store/{sqlite,postgres}/forge.rs`, `src/store/mod.rs`, both backend `mod.rs`, `src/store/metered.rs`, `tests/common/pausing_store.rs`, `tests/store_forge.rs`, `tests/store_isolation/forge.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum AccountStatus { Active, Suspended, Removed }
  pub enum AccountBinding { Auto, State }                      // "auto" | "state"
  pub enum RepoSelection { All, Selected }
  pub struct ForgeAccountWrite<'a> { pub forge: &'a str, pub host: &'a str,
      pub external_id: &'a str, pub account_login: &'a str, pub account_kind: &'a str,
      pub app_id: &'a str, pub selection: RepoSelection, pub repositories: &'a [String],
      pub permissions: &'a serde_json::Value, pub events: &'a [String],
      pub status: AccountStatus, pub binding: AccountBinding, pub now: OffsetDateTime }
  #[derive(Debug, Clone, PartialEq)]
  pub struct ForgeAccount { pub id: Uuid, pub forge: String, pub host: String,
      pub external_id: String, pub account_login: String, pub account_kind: String,
      pub app_id: String, pub selection: RepoSelection, pub repositories: Vec<String>,
      pub permissions: serde_json::Value, pub events: Vec<String>, pub status: AccountStatus,
      pub binding: AccountBinding, pub bound_at: OffsetDateTime,
      pub refreshed_at: OffsetDateTime, pub created_at: OffsetDateTime,
      pub updated_at: OffsetDateTime }
  impl ForgeAccount {
      /// `All`, or `repositories` holds `repo_path` (ASCII case-insensitive). Ignores status.
      pub fn covers(&self, repo_path: &str) -> bool;
  }

  /// Insert, or update every column except id, binding, bound_at and created_at (the first
  /// binding is kept). refreshed_at = updated_at = now.
  async fn upsert_forge_account(&self, a: &ForgeAccountWrite<'_>) -> StoreResult<ForgeAccount>;
  /// Every account on (forge, host), by external_id.
  async fn list_forge_accounts(&self, forge: &str, host: &str) -> StoreResult<Vec<ForgeAccount>>;
  async fn set_forge_account_status(&self, forge: &str, host: &str, external_id: &str,
      status: AccountStatus, now: OffsetDateTime) -> StoreResult<bool>;
  ```
- Tests: `covers_selected_and_all` (unit), `upsert_account_round_trips`,
  `upsert_keeps_first_binding`, `list_accounts_by_host`, `set_account_status`, and
  `scope_isolation_forge_accounts`.
- [x] Steps 1–5 done. Commit `feat: forge accounts (installation bindings) in the store`.

### Task 4: Credential sealing under `AXL_SECRET_KEY`

Owner decision A (2026-12-09): forge credentials reuse `AXL_SECRET_KEY` and its
XChaCha20-Poly1305 seal. There is no second key variable and no new cipher.

**Files:**
- Modify: `src/delivery/seal.rs` (key id, credential AAD, credential seal and open, tests)
- Test: unit tests in `seal.rs`

**Interfaces:**
- Consumes: `SecretKey` (`AXL_SECRET_KEY`, already parsed into `ServerConfig.secret_key`),
  `ForgeCredentialKind` and `CredentialPurpose` (Task 2).
- Produces in `src/delivery/seal.rs`:
  ```rust
  impl SecretKey {
      /// The first 8 hex digits of SHA-256("axl secret key id v1" || key), stored with each
      /// sealed credential so a row sealed under another key is named, not just unopenable.
      pub fn key_id(&self) -> String;
  }
  /// A credential sealed for `forge_credentials`: standard base64 of nonce‖ciphertext‖tag
  /// (the layout `seal` writes) and the sealing key's id. Debug hides `sealed`.
  #[derive(Clone)]
  pub struct SealedCredential { pub sealed: String, pub key_id: String }
  #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
  pub enum OpenError {
      #[error("sealed under key {stored}")] KeyMismatch { stored: String },
      #[error("the sealed value does not open")] Corrupt,
  }
  /// b"axl/forge-credential/v1|{forge}|{host}|{kind}|{purpose}"
  pub fn credential_aad(forge: &str, host: &str, kind: ForgeCredentialKind,
                        purpose: CredentialPurpose) -> Vec<u8>;
  /// XChaCha20-Poly1305 with `aad`, a random 24-byte nonce first.
  pub fn seal_credential(key: &SecretKey, aad: &[u8], plain: &str) -> SealedCredential;
  /// KeyMismatch when key_id differs from key.key_id(); Corrupt on bad base64, a short
  /// value, a failed tag (other AAD, tampering) or non-UTF-8 plaintext.
  pub fn open_credential(key: &SecretKey, aad: &[u8], sealed: &str, key_id: &str)
      -> Result<secrecy::SecretString, OpenError>;
  ```
  The webhook `seal`/`open` (no AAD) stay as they are.

- [ ] **Step 1: Write the failing tests** in `seal.rs`:
  ```rust
  #[test] fn credential_round_trip()             // seal "ghp_x" → open with the same key and aad == "ghp_x"
  #[test] fn credential_other_key_is_key_mismatch()  // sealed under A, opened with B →
                                                     // KeyMismatch{stored: A.key_id()}
  #[test] fn credential_other_aad_is_corrupt()   // aad pat/read vs pat/merge → Corrupt
  #[test] fn credential_tampered_is_corrupt()    // one flipped byte; a cut value; bad base64 → Corrupt
  #[test] fn credential_nonces_differ()          // two seals of one plaintext differ
  #[test] fn key_id_is_stable_and_short()        // 8 lowercase hex; same key → same id; other key → other id
  #[test] fn credential_aad_words()              // == b"axl/forge-credential/v1|github|github.com|pat|read"
  #[test] fn sealed_credential_debug_hides_value()
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::seal`. Expected: FAIL.
- [ ] **Step 3: Implement** with `chacha20poly1305::aead::{Aead, Payload}`, `getrandom` and
  `base64::STANDARD`.
- [ ] **Step 4: Run** the same command. Expected: PASS.
- [ ] **Step 5: Commit** `feat: seal forge credentials under AXL_SECRET_KEY with a key id`

### Task 5: Named credential sources and errors

**Files:**
- Create: `src/delivery/github/permissions.rs`
- Modify: `src/delivery/github/credentials.rs`, `src/delivery/github/mod.rs` (`pub mod permissions;`)
- Test: unit tests in both files

**Interfaces:**
- Produces in `credentials.rs`:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Hash)]
  pub enum CredentialSource {
      App { installation_id: i64, account: String },
      StoredPat { id: Uuid, purpose: TokenPurpose, last4: String },
      Env { var: &'static str },          // "AXL_GITHUB_TOKEN" | "AXL_GITHUB_MERGE_TOKEN"
      Static,                             // StaticToken (tests, embedders)
  }
  impl CredentialSource {
      /// Stable, secret-free key: "app:installation/7", "pat:stored/read/<first 8 of id>",
      /// "env:AXL_GITHUB_TOKEN", "static". It keys the engine's lanes and fills
      /// pr_snapshots.credential.
      pub fn label(&self) -> String;
      /// Shown in errors: "App", "Stored read token", "AXL_GITHUB_TOKEN", "Token".
      pub fn short(&self) -> String;
      /// Shown in status lines: "GitHub App installation 7 (acme)", "stored read token …abcd".
      pub fn describe(&self) -> String;
  }
  #[derive(Debug, Clone)]
  pub struct Resolved { pub token: SecretToken, pub source: CredentialSource }
  #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
  pub enum CredentialError {
      Unavailable,                                   // "credentials_unavailable" (store read failed)
      NoSecretKey { what: String },                 // "no_secret_key"
      KeyMismatch { what: String, key_id: String },  // "key_mismatch"
      Corrupt { what: String },                      // "credential_corrupt"
      Invalid { what: String, reason: Option<String> }, // "invalid_credential"
      AppKey,                                        // "app_key_invalid"
      AppAuth,                                       // "app_auth_failed"
      InstallationSuspended { installation_id: i64, account: String }, // "installation_suspended"
      InstallationMissing { installation_id: i64, account: String },   // "installation_missing"
      Mint(String),                                  // "token_mint_failed" (5xx, network)
  }
  impl CredentialError { pub fn class(&self) -> &'static str; }
  ```
  `what` is a `CredentialSource::describe()` or `"the stored GitHub App"`. These are the
  Display texts. Each names the credential and says what to do:
  - `NoSecretKey`: "{what} is stored, but AXL_SECRET_KEY is not set"
  - `KeyMismatch`: "{what} was stored under key {key_id}; AXL_SECRET_KEY is another key: store it again"
  - `Invalid`: "GitHub rejected {what}; store a new one"
  - `AppKey`: "the GitHub App private key is not a usable RSA key"
  - `AppAuth`: "GitHub rejected the App's signed token: check the App ID and private key"
  - `InstallationSuspended`: "the GitHub App installation {id} ({account}) is suspended"
  - `InstallationMissing`: "the GitHub App installation {id} ({account}) no longer exists"
- Trait `GithubCredentials` gains three methods with default bodies:
  ```rust
  /// The token and where it came from. Default: token_for, source Static.
  async fn resolve(&self, repo: &RepoRef, purpose: TokenPurpose)
      -> Result<Option<Resolved>, CredentialError>;
  /// Which credential resolve would use, without minting or decrypting. Default: resolve.
  async fn source_for(&self, repo: &RepoRef, purpose: TokenPurpose)
      -> Result<Option<CredentialSource>, CredentialError>;
  /// GitHub answered 401 for a request made with `source`. Default: nothing.
  async fn report_unauthorized(&self, source: &CredentialSource);
  ```
  `PurposeTokens` overrides `resolve` and `source_for` with `Env` sources. `ByPurpose`
  delegates all three to the provider of the purpose. `StaticToken` keeps the defaults.
- Produces in `permissions.rs`:
  ```rust
  /// "pull_requests=write" → "Pull requests: write". "," joins with " and ", ";" (GitHub's
  /// alternatives) with ", or ". A "graphql: …" path passes through unchanged.
  pub fn describe(accepted: &str) -> String;
  /// "App missing Pull requests: write on acme/web"; without a permission:
  /// "App lacks a permission on acme/web".
  pub fn missing_message(source_short: &str, permission: Option<&str>, repo: &str) -> String;
  ```
  Names: metadata Metadata, contents Contents, pull_requests Pull requests, checks Checks,
  statuses Commit statuses, deployments Deployments, workflows Workflows, issues Issues,
  actions Actions, administration Administration. Any other name has `_` replaced by a
  space and its first letter capitalised.

- [ ] **Step 1: Write the failing tests:**
  ```rust
  // credentials.rs
  #[test] fn source_labels_are_secret_free()     // every variant's label() as listed; StoredPat
                                                 // label holds no last4
  #[tokio::test] async fn purpose_tokens_resolve_with_env_sources()
      // Read → Env{"AXL_GITHUB_TOKEN"}, Merge → Env{"AXL_GITHUB_MERGE_TOKEN"}, no merge → None
  #[tokio::test] async fn by_purpose_keeps_sources()   // labels survive ByPurpose
  #[tokio::test] async fn static_token_source_is_static()
  #[test] fn credential_error_classes()          // every variant's class() is the word above
  #[test] fn errors_name_the_credential()        // KeyMismatch Display contains "stored read token …abcd"
                                                 // and "key 1a2b3c4d"
  // permissions.rs
  #[test] fn describe_single()                   // "pull_requests=write" → "Pull requests: write"
  #[test] fn describe_all_and_alternatives()     // "contents=read,pull_requests=read; issues=read" →
                                                 // "Contents: read and Pull requests: read, or Issues: read"
  #[test] fn describe_unknown_and_graphql()      // "foo_bar=read" → "Foo bar: read";
                                                 // "graphql: repository.pullRequests" unchanged
  #[test] fn missing_message_names_repo()        // ("App", Some("pull_requests=write"), "acme/web") →
                                                 // "App missing Pull requests: write on acme/web"
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::github::credentials delivery::github::permissions`.
  Expected: FAIL.
- [ ] **Step 3: Implement.** `CredentialError` gains `Clone, PartialEq, Eq`. The old
  `Unavailable` keeps its Display text.
- [ ] **Step 4: Run** the same command, plus `cargo test --lib` (existing users of
  `CredentialError` still compile). Expected: PASS.
- [ ] **Step 5: Commit** `feat: name GitHub credential sources and their errors`

### Task 6: GitHub App: config, JWT, installation tokens

**Files:**
- Create: `src/delivery/github/app.rs`, `tests/github_app.rs`, and `tests/fixtures/github_app_key_pkcs1.b64`, `github_app_key_pkcs8.b64`, `github_app_key_pub.b64`. The fixtures are base64 DER of one test-only 2048-bit key: `openssl genrsa -traditional 2048`, then `openssl rsa -outform DER`, `openssl pkcs8 -topk8 -nocrypt -outform DER` and `openssl rsa -RSAPublicKey_out -outform DER`, each piped through `base64`. They are stored without a PEM header so secret scanners and push protection don't flag them, and the tests wrap them in PEM.
- Modify:
  - `Cargo.toml`: `ring = "0.17.14"`, for RS256 only. It is already resolved in
    `Cargo.lock` through rustls, so the dependency graph does not change and `cargo deny`
    needs no exception.
  - `src/delivery/github/mod.rs`: `pub mod app;`, the config fields, parsing and tests.
  - `src/config.rs`: three `ConfigError` variants.
- Test: unit tests in `app.rs` and `github/mod.rs`; `tests/github_app.rs` against `GithubStub`

**Interfaces:**
- Consumes: `CredentialError` (Task 5), `SecretToken`, `REQUEST_TIMEOUT`, `next_page` (`client.rs`), `RepoSelection` (Task 3).
- Produces:
  ```rust
  pub const JWT_BACKDATE: Duration = Duration::seconds(60);
  pub const JWT_LIFETIME: Duration = Duration::minutes(9);
  pub const TOKEN_REFRESH_MARGIN: Duration = Duration::minutes(5);
  #[derive(Debug, thiserror::Error)]
  #[error("not an RSA private key in PEM (PKCS#1 or PKCS#8)")]
  pub struct AppKeyError;
  /// App ID, private key and webhook secret. Debug redacts the key and the secret.
  #[derive(Clone)]
  pub struct AppSecrets { pub app_id: String, /* private_key: SecretString,
                          webhook_secret: Option<SecretString>, signer: Arc<RsaKeyPair> */ }
  impl AppSecrets {
      /// Parses the key once. Literal "\n" sequences count as newlines (env injection).
      pub fn new(app_id: String, private_key_pem: &str, webhook_secret: Option<String>)
          -> Result<Self, AppKeyError>;
      pub fn webhook_secret(&self) -> Option<&SecretString>;
      /// RS256 JWT: header {"alg":"RS256","typ":"JWT"}, claims {iat: now-60s,
      /// exp: now+9min, iss: app_id}, base64url without padding.
      pub fn jwt(&self, now: OffsetDateTime) -> SecretToken;
      /// The JSON stored, sealed, in a kind=app row: {"app_id","private_key","webhook_secret"}.
      pub fn to_stored_json(&self) -> secrecy::SecretString;
      pub fn from_stored_json(s: &secrecy::SecretString) -> Result<Self, AppKeyError>;
  }
  #[derive(Debug, Clone)]
  pub struct InstallationToken { pub token: SecretToken, pub expires_at: OffsetDateTime }
  #[derive(Debug, Clone, PartialEq)]
  pub struct Installation { pub id: i64, pub account_login: String, pub account_kind: String,
      pub selection: RepoSelection, pub permissions: serde_json::Value,
      pub events: Vec<String>, pub suspended: bool }
  pub struct AppClient { /* reqwest::Client (no redirects, REQUEST_TIMEOUT), api_url */ }
  impl AppClient {
      pub fn new(api_url: String) -> Self;
      pub async fn app_slug(&self, app: &AppSecrets, now: OffsetDateTime) -> Result<String, CredentialError>;  // GET /app
      pub async fn installations(&self, app: &AppSecrets, now: OffsetDateTime)
          -> Result<Vec<Installation>, CredentialError>;     // GET /app/installations, per_page=100, ≤30 pages
      pub async fn installation(&self, app: &AppSecrets, id: i64, now: OffsetDateTime)
          -> Result<Option<Installation>, CredentialError>;  // 404 → None
      pub async fn installation_repos(&self, token: &SecretToken)
          -> Result<Vec<String>, CredentialError>;           // GET /installation/repositories, lowercased full_name
      pub async fn mint(&self, app: &AppSecrets, installation_id: i64, account: &str,
          now: OffsetDateTime) -> Result<InstallationToken, CredentialError>;
          // POST /app/installations/{id}/access_tokens
  }
  /// One slot per installation behind a tokio Mutex, so a cold cache mints once.
  pub struct TokenCache { /* Mutex<HashMap<i64, Arc<tokio::sync::Mutex<Option<InstallationToken>>>>> */ }
  impl TokenCache {
      pub fn new() -> Self;
      /// The cached token while now < expires_at - TOKEN_REFRESH_MARGIN, else mint() and keep it.
      pub async fn get_or_mint<F, Fut>(&self, installation_id: i64, now: OffsetDateTime, mint: F)
          -> Result<SecretToken, CredentialError>
      where F: FnOnce() -> Fut, Fut: Future<Output = Result<InstallationToken, CredentialError>>;
      pub fn forget(&self, installation_id: i64);
  }
  ```
- Error mapping for App endpoints:
  - 401 → `AppAuth`;
  - on `mint`: 403 → `InstallationSuspended`, 404 → `InstallationMissing`;
  - 5xx, network or timeout → `Mint("HTTP 502")` or `Mint("request failed")`;
  - an undecodable body → `Mint("decode")`.

  No error text holds a URL, token or JWT.
- Config (`GithubConfig`):
  - `app: Option<AppSecrets>` comes from `AXL_GITHUB_APP_ID` together with
    `AXL_GITHUB_APP_PRIVATE_KEY`.
  - `webhook_secret: Option<SecretToken>` comes from `AXL_GITHUB_WEBHOOK_SECRET`. It is read
    now and used in DE 5/8.
  - New `ConfigError` variants: `GithubAppIncomplete` ("AXL_GITHUB_APP_ID and
    AXL_GITHUB_APP_PRIVATE_KEY must be set together"), `GithubAppId(String)` ("must be a
    positive integer") and `GithubAppKey` ("AXL_GITHUB_APP_PRIVATE_KEY is not an RSA private
    key in PEM (PKCS#1 or PKCS#8)", which never echoes the key).

- [ ] **Step 1: Write the failing tests:**
  ```rust
  // app.rs
  #[test] fn parse_pkcs1_and_pkcs8()             // both fixtures wrapped as PEM → Ok
  #[test] fn parse_accepts_escaped_newlines()    // PEM with literal "\n" → Ok
  #[test] fn parse_rejects_garbage()             // "not a key" → Err(AppKeyError); Display lacks the input
  #[test] fn jwt_claims_and_signature()          // header alg RS256; claims iss "123", iat T0-60,
                                                 // exp T0+540; signature verifies with the pub fixture
                                                 // (ring RSA_PKCS1_2048_8192_SHA256)
  #[test] fn stored_json_round_trip()            // to_stored_json → from_stored_json: same app_id,
                                                 // same jwt at T0, same webhook secret
  #[test] fn app_secrets_debug_redacted()        // Debug lacks "PRIVATE KEY" text and the webhook secret
  // github/mod.rs
  #[test] fn github_app_config()                 // both set → Some(app_id "123"); id only →
                                                 // GithubAppIncomplete; "abc" → GithubAppId; bad key →
                                                 // GithubAppKey; AXL_GITHUB_WEBHOOK_SECRET read
  // tests/github_app.rs
  #[tokio::test] async fn mint_reads_token_and_expiry()
      // POST /app/installations/7/access_tokens 201 {"token":"ghs_x","expires_at":"…"} →
      // token "ghs_x", expires_at parsed; the request's Authorization is "Bearer <jwt>" whose
      // claims say iss "123"
  #[tokio::test] async fn mint_error_classes()
      // 401 → AppAuth; 403 → InstallationSuspended{7,"acme"}; 404 → InstallationMissing; 502 → Mint
  #[tokio::test] async fn installations_paged()   // two pages (Link next) → 3 installations;
                                                  // repository_selection "all" → All
  #[tokio::test] async fn installation_repos_lowercased()   // "Acme/Web" → "acme/web"
  #[tokio::test] async fn token_cache_reuses_until_margin()
      // expires T0+60m: get at T0 mints; at T0+54m reuses (1 POST); at T0+56m mints again (2 POSTs)
  #[tokio::test] async fn concurrent_get_or_mint_mints_once()
      // 10 concurrent get_or_mint on a cold cache, stub delay 50 ms → 1 POST
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::github::app delivery::github::tests` and
  `cargo test --test github_app`. Expected: FAIL.
- [ ] **Step 3: Implement.** Use `ring::signature::RsaKeyPair::from_der` (PKCS#1) or
  `from_pkcs8`, `RSA_PKCS1_SHA256` and `ring::rand::SystemRandom`. Decode PEM with the
  `base64` crate by stripping the `-----BEGIN/END …-----` lines. Use the stub headers the
  engine transport uses (`Accept`, `User-Agent: axle`, `X-GitHub-Api-Version`).
- [ ] **Step 4: Run** the same commands. Expected: PASS.
- [ ] **Step 5: Commit** `feat: GitHub App JWT and cached installation tokens`

### Task 7: `CredentialResolver`

**Files:**
- Create: `src/delivery/github/resolver.rs`, `tests/github_resolver.rs`
- Modify:
  - `src/delivery/github/mod.rs`: `pub mod resolver;`.
  - `src/settings.rs`: the `delivery.write_credential` key and its `Effective` reader.
- Test: `tests/github_resolver.rs` (a SQLite store from `common::sqlite_store`, `GithubStub`, `TestClock`); the settings unit test

**Interfaces:**
- Consumes: Tasks 2 to 6; `store::list_project_delivery`, `service::settings::all_effective`.
- Produces:
  ```rust
  pub const RESOLVE_CACHE_TTL: Duration = Duration::seconds(60);
  pub const APP_CACHE_TTL: Duration = Duration::minutes(5);
  pub const TOUCH_EVERY: Duration = Duration::minutes(10);
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum Binding { Auto, SignedState }
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum WriteCredential { App, Pat }              // delivery.write_credential
  pub struct CredentialResolver { /* store, clock, host, env: PurposeTokens,
      env_app: Option<AppSecrets>, env_webhook: Option<SecretToken>,
      secret_key: Option<SecretKey>, client: AppClient, tokens: TokenCache, binding,
      caches (Mutex, each with its loaded_at), touched: Mutex<HashMap<Uuid, OffsetDateTime>> */ }
  impl CredentialResolver {
      /// Binding defaults to SignedState. No I/O.
      pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, api_url: String,
          env: PurposeTokens, env_app: Option<AppSecrets>, env_webhook: Option<SecretToken>,
          secret_key: Option<SecretKey>) -> Self;
      pub fn with_binding(self, binding: Binding) -> Self;
      pub fn binding(&self) -> Binding;
      pub fn host(&self) -> &str;                        // github_host(api_url)
      pub fn secret_key(&self) -> Option<&SecretKey>;
      pub fn app_client(&self) -> &AppClient;
      /// env_app when set (with env_webhook over its secret), else the stored kind=app row
      /// opened under the key; None when neither. Cached APP_CACHE_TTL.
      pub async fn app(&self) -> Result<Option<AppSecrets>, CredentialError>;
      /// The webhook secret DE 5/8 verifies with: env, else the app row's.
      pub async fn webhook_secret(&self) -> Result<Option<SecretString>, CredentialError>;
      /// Clears every cache (each service write calls it).
      pub fn invalidate(&self);
      /// Env token, env App, a stored app row, or any stored PAT.
      pub async fn has_any_source(&self) -> bool;
      /// Pat when any project whose repo is `repo` sets delivery.write_credential = "pat".
      pub async fn write_credential(&self, repo: &RepoRef) -> WriteCredential;
      /// The bot identity: App → "<slug>[bot]" (GET /app, cached with the App); a stored PAT →
      /// its account_login; env → None (DE 3/8 decides whether to read GET /user).
      pub async fn identity(&self, repo: &RepoRef, purpose: TokenPurpose)
          -> Result<Option<String>, CredentialError>;
  }
  #[async_trait] impl GithubCredentials for CredentialResolver {
      // token_for = resolve().map(|r| r.token); resolve, source_for and report_unauthorized
      // as below
  }
  ```
- Resolution algorithm (`source_for` runs steps 1 to 3 without minting or decrypting;
  `resolve` adds the token):
  1. **App tier.** Skip it for `Merge` when `write_credential(repo) == Pat`. If `app()`
     returns `Some` and an account from `list_forge_accounts(forge, host)` (cached) covers
     the repo and has status `active` or `suspended`:
     - `suspended` → `Err(InstallationSuspended)`;
     - otherwise, `TokenCache::get_or_mint`. Mint errors are returned as they are, and
       `InstallationMissing` also calls `set_forge_account_status(.., Removed)`.

     An error from `app()` itself (a stored app row that doesn't open) is returned only
     when some account covers the repo; with no covering account the tier is not chosen.
  2. **Stored PAT tier.** `forge_credential_sealed(forge, host, Pat, purpose)` (cached):
     - `invalid` → `Err(Invalid { reason })`;
     - no key → `Err(NoSecretKey)`;
     - `open` returns `KeyMismatch` → `Err(KeyMismatch)`, and `Corrupt` → `Err(Corrupt)`;
     - otherwise `Ok`, and the credential is touched when its last touch is older than
       `TOUCH_EVERY`.
  3. **Env tier:** `PurposeTokens`.
  4. `Ok(None)`.
- `report_unauthorized`: a `StoredPat` → `set_forge_credential_status(Invalid, "GitHub
  answered 401")` plus `invalidate()`. An `App` → `tokens.forget(id)`. An `Env` or `Static`
  source → nothing (the caller logs it).
- Setting: `delivery.write_credential`, `Kind::Choice(&["app", "pat"])`, `per_project:
  true`, `enforced: true`, default `"app"`. Label: "Write credential". Help: "Which GitHub
  credential writes and merges in this project's repository: app uses the GitHub App when
  it is installed there, else a token; pat always uses a token (for branch rules that let
  only named people merge)." `Effective::write_credential() -> &str`.

- [ ] **Step 1: Write the failing tests** in `tests/github_resolver.rs`, each building a
  resolver over a fresh SQLite store:
  ```rust
  #[tokio::test] async fn env_only_resolution_unchanged()
      // no app, no rows → Read: Env "AXL_GITHUB_TOKEN" with the same token text; Merge: Env
      // "AXL_GITHUB_MERGE_TOKEN"; no merge token → None; stub saw 0 requests
  #[tokio::test] async fn app_covers_repo_wins()
      // env app + account Selected ["acme/web"] → Read acme/web: App{7,"acme"}, token "ghs_x";
      // acme/other → Env
  #[tokio::test] async fn stored_pat_beats_env()
      // stored pat/read → StoredPat; Merge without a stored merge row → Env merge
  #[tokio::test] async fn failed_app_mint_does_not_fall_back()
      // mint 403 → Err(InstallationSuspended); stub saw only the mint POST; no env token returned
  #[tokio::test] async fn invalid_stored_pat_does_not_fall_back_to_env()
      // stored pat/read status Invalid → Err(Invalid{reason}), env token set but not returned
  #[tokio::test] async fn stored_pat_without_key_is_named()
      // row sealed under K, resolver secrets None → Err(NoSecretKey{what contains "stored read token"})
  #[tokio::test] async fn key_mismatch_is_named()
      // row under K1, resolver K2 → Err(KeyMismatch{key_id: K1.key_id()})
  #[tokio::test] async fn write_credential_pat_skips_app_for_merge()
      // project (repo acme/web) sets delivery.write_credential = "pat" → Merge: StoredPat or Env;
      // Read: still App
  #[tokio::test] async fn suspended_account_errors()   // covering account Suspended → Err(InstallationSuspended)
  #[tokio::test] async fn missing_installation_marks_removed()
      // mint 404 → Err(InstallationMissing); account status Removed; the next resolve → Env
  #[tokio::test] async fn report_unauthorized_by_source()
      // StoredPat → row Invalid; App → next resolve mints again (2 POSTs); Env → no store write
  #[tokio::test] async fn env_app_overrides_stored_app()
      // stored app id 999 and env app id 123 → mint JWT iss "123"
  #[tokio::test] async fn stored_app_reloads_after_invalidate()
      // no env app; put an app row, invalidate() → app() is Some without a restart
  #[tokio::test] async fn source_for_never_mints()      // App tier source_for → stub saw 0 requests
  #[tokio::test] async fn last_used_touched_at_most_every_10_min()
      // resolves at T0, T0+5m, T0+11m → last_used_at T0, then T0+11m
  #[tokio::test] async fn identity_from_app_and_pat()
      // App: GET /app {"slug":"axle-bot"} → "axle-bot[bot]"; StoredPat with account_login "mario" → "mario"
  ```
  ```rust
  // settings.rs
  #[test] fn write_credential_setting()   // default "app"; "pat" ok; "auto" and true rejected
  ```
- [ ] **Step 2: Run** `cargo test --test github_resolver` and `cargo test --lib settings`.
  Expected: FAIL.
- [ ] **Step 3: Implement** `resolver.rs` and the setting.
- [ ] **Step 4: Run** the same commands. Expected: PASS.
- [ ] **Step 5: Commit** `feat: per-repo GitHub credential resolution (App, stored PAT, env)`

### Task 8: Credential service, installation sync and the signed install `state`

**Files:**
- Create: `src/delivery/install_state.rs`, `src/service/forge_credentials.rs`, `tests/forge_credentials_service.rs`
- Modify: `src/delivery/mod.rs` (`pub mod install_state;`), `src/service/mod.rs` (`pub mod forge_credentials;`)

**Interfaces:**
- Consumes: the resolver (Task 7), `AppClient` (Task 6), `seal` (Task 4), the store
  (Tasks 2 and 3), `ScopeId`.
- Produces:
  ```rust
  // install_state.rs
  pub const INSTALL_STATE_TTL: Duration = Duration::hours(1);
  #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
  pub enum StateError { Malformed, BadSignature, Expired }
  /// base64url(JSON {"s": scope, "e": unix expiry}) + "." + base64url(HMAC-SHA256(k, payload)),
  /// k = HMAC-SHA256(AXL_SECRET_KEY, "axl install state v1").
  pub fn sign(key: &SecretKey, scope: ScopeId, now: OffsetDateTime) -> String;
  /// Constant-time signature check, then expiry.
  pub fn verify(key: &SecretKey, state: &str, now: OffsetDateTime) -> Result<ScopeId, StateError>;

  // service/forge_credentials.rs
  #[derive(Debug, thiserror::Error)]
  pub enum ForgeCredentialError {
      #[error("storing a credential needs AXL_SECRET_KEY")] NoSecretKey,
      #[error("GitHub rejected the token")] Rejected,
      #[error(transparent)] AppKey(#[from] AppKeyError),
      #[error(transparent)] Credential(#[from] CredentialError),
      #[error("no GitHub App is configured")] NoApp,
      #[error("GitHub shows no installation {0} of this App")] NoInstallation(i64),
      #[error(transparent)] Store(#[from] StoreError),
  }
  #[derive(Debug, Default, PartialEq, Eq)]
  pub struct SyncReport { pub bound: usize, pub refreshed: usize, pub removed: usize,
                          pub unbound: Vec<i64> }
  pub struct ForgeCredentialService { /* store, clock, resolver: Arc<CredentialResolver> */ }
  impl ForgeCredentialService {
      pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, resolver: Arc<CredentialResolver>) -> Self;
      /// Refused without a key (no request sent). Verifies with GET /user: 401 → Rejected.
      /// Records login, last4 and github-authentication-token-expiration as expires_at, then
      /// seals and puts the row and invalidates the resolver.
      pub async fn store_pat(&self, purpose: TokenPurpose, token: SecretString, by: &str)
          -> Result<ForgeCredentialInfo, ForgeCredentialError>;
      /// Refused without a key. Parses the key (AppKey), verifies with GET /app (the JWT),
      /// stores kind=app purpose=any (account_login = slug), invalidates.
      pub async fn store_app(&self, app_id: String, private_key_pem: &str,
          webhook_secret: Option<String>, by: &str) -> Result<ForgeCredentialInfo, ForgeCredentialError>;
      /// Revoked (sealed value wiped), invalidates. false when already revoked or unknown.
      pub async fn revoke(&self, id: Uuid) -> Result<bool, ForgeCredentialError>;
      pub async fn list(&self) -> Result<Vec<ForgeCredentialInfo>, ForgeCredentialError>;
      /// GET /app/installations. Auto: upsert each (binding auto) with its repositories (All,
      /// or installation_repos with a freshly minted token). SignedState: refresh only the
      /// accounts already bound in this scope; others go to `unbound`. A bound account
      /// missing from the list → Removed; suspended → Suspended. Invalidates. NoApp without an App.
      pub async fn sync_installations(&self) -> Result<SyncReport, ForgeCredentialError>;
      /// For a caller that has already verified a state naming this scope: GET
      /// /app/installations/{id} (None → NoInstallation), then upsert with binding state.
      pub async fn bind_installation(&self, installation_id: i64)
          -> Result<ForgeAccount, ForgeCredentialError>;
      /// sync_installations at start and every ACCOUNTS_REFRESH until shutdown; each failure
      /// is logged as "axl: GitHub App: sync: <class>: <message>"; no-op without an App.
      pub async fn run_refresh(self: Arc<Self>, shutdown: Shutdown);
  }
  pub const ACCOUNTS_REFRESH: std::time::Duration = std::time::Duration::from_secs(3600);
  ```
  The stored `last4` is the token's last 4 characters, `ForgeCredentialKind::Pat`, and the
  purpose from `TokenPurpose`. `created_by` is `by`, which DE 6/8 fills with the owner
  grant's label.

- [ ] **Step 1: Write the failing tests:**
  ```rust
  // install_state.rs
  #[test] fn sign_verify_round_trip()        // verify(sign(k, s, T0), T0+59m) == Ok(s)
  #[test] fn expired_state_refused()         // at T0+61m → Expired
  #[test] fn tampered_state_refused()        // one changed payload char → BadSignature; "x" → Malformed
  #[test] fn other_key_refused()             // signed with K1, verified with K2 → BadSignature
  // tests/forge_credentials_service.rs
  #[tokio::test] async fn store_pat_refused_without_key()      // Err(NoSecretKey); 0 requests; list empty
  #[tokio::test] async fn store_pat_verifies_and_seals()
      // GET /user 200 {"login":"mario"} + github-authentication-token-expiration
      // "2027-01-31 00:00:00 UTC" → info last4 "wxyz", account_login "mario", expires_at set;
      // raw sealed value ≠ token; resolver Read → StoredPat with that token
  #[tokio::test] async fn store_pat_rejected_token()           // GET /user 401 → Err(Rejected); no row
  #[tokio::test] async fn store_app_verifies_with_jwt()
      // GET /app 200 {"slug":"axle-bot"} → kind App row; resolver.app() Some(app_id "123");
      // bad PEM → Err(AppKey) and 0 requests
  #[tokio::test] async fn revoke_credential()                  // revoke → true; list empty; resolver → Env
  #[tokio::test] async fn sync_auto_binds_all()
      // Auto; installations 7 (selected) and 8 (all); 7's repositories ["acme/web"] →
      // 2 accounts, binding Auto; report.bound == 2
  #[tokio::test] async fn sync_never_auto_binds_in_signed_state_mode()
      // SignedState, same stub → 0 accounts; report.unbound == [7, 8]
  #[tokio::test] async fn sync_refreshes_bound_accounts_in_signed_mode()
      // account 7 already bound (State) → refreshed (repositories updated), 8 unbound
  #[tokio::test] async fn sync_marks_removed_and_suspended()
      // bound 9 missing from the list → Removed; 7 with suspended_at → Suspended
  #[tokio::test] async fn bind_installation_binds_with_state()  // GET /app/installations/7 200 → binding State
  #[tokio::test] async fn bind_unknown_installation_refused()   // 404 → Err(NoInstallation(7)); no row
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::install_state` and
  `cargo test --test forge_credentials_service`. Expected: FAIL.
- [ ] **Step 3: Implement** both files.
- [ ] **Step 4: Run** the same commands. Expected: PASS.
- [ ] **Step 5: Commit** `feat: forge credential service, installation sync and signed install state`

### Task 9: Engine transport, one lane per resolved credential

**Files:**
- Modify:
  - `src/delivery/engine/forge.rs`: `ObserveError` changes.
  - `src/delivery/engine/queue.rs`: `retry_at`.
  - `src/delivery/engine/github/transport.rs` and `src/delivery/engine/github/mod.rs`:
    `GithubForgeOptions` loses `credential_label`; `observed_with` comes from the resolved
    label.
  - `src/delivery/engine/shadow.rs`: drop the fixed label.
  - The DE 1/8 tests that name the old variants or labels: `tests/engine_github.rs`,
    `tests/engine_observe.rs`, `tests/engine_shadow.rs`, and the unit tests in `forge.rs`
    and `queue.rs`.
- Test: `tests/engine_github.rs` (a `FakeCreds: GithubCredentials` that answers a scripted `Result<Option<Resolved>>` per repo and records `report_unauthorized` calls)

**Interfaces:**
- Consumes: `GithubCredentials::resolve` and `report_unauthorized`, `CredentialSource::label`
  and `short`, `CredentialError::class` (Task 5); `permissions::describe` (Task 5).
- Produces:
  ```rust
  // forge.rs: ObserveError changes
  #[error("{credential} {}", missing_text(.permission))]   // "App missing Pull requests: read" /
  MissingPermission { credential: String, permission: Option<String> },  // "App lacks a permission"
  #[error("GitHub rejected {credential}")]
  InvalidCredential { credential: String },
  #[error("{message}")]
  Credential { class: &'static str, message: String },  // class() returns `class`
  // queue.rs retry_at: Credential with class "token_mint_failed" or
  // "credentials_unavailable" backs off like Transient; any other Credential like
  // InvalidCredential (now + max(reconcile, 15 min)).

  // transport.rs
  struct Lane { permits: Semaphore, state: Mutex<CredState> }  // CredState as in DE 1/8
  pub struct Transport { /* http, api_url, creds, concurrency, budget_percent,
                            lanes: Mutex<HashMap<String, Arc<Lane>>>, clock */ }
  impl Transport {
      /// As before, also returning the label of the credential that answered.
      pub async fn graphql<T: DeserializeOwned>(&self, repo: &RepoRef, query: &str,
          vars: serde_json::Value) -> Result<(T, String), ObserveError>;
      pub async fn rest_get<T: DeserializeOwned>(&self, repo: &RepoRef, path_and_query: &str)
          -> Result<(T, Option<u32>), ObserveError>;
  }
  ```
- In `send`, the order is:
  1. `creds.resolve(repo, Read)`, before any permit. `Ok(None)` → `NoCredential`;
     `Err(e)` → `Credential { class: e.class(), message: e.to_string() }`.
  2. The lane for `source.label()`, created on first use with `concurrency` permits and
     `budget_percent` budgets.
  3. A permit, then the lane's precheck (backoff and budget), then the request.

  A 401 → `creds.report_unauthorized(&source)` and `InvalidCredential { credential:
  source.short() }`. A permission 403 → `MissingPermission { credential: source.short(),
  permission }`. A limit backs off only that lane.

- [ ] **Step 1: Write the failing tests:**
  ```rust
  // forge.rs
  #[test] fn missing_permission_names_credential()
      // {credential "App", Some("pull_requests=read")} Display == "App missing Pull requests: read";
      // class() "missing_permission"
  #[test] fn credential_error_class_passes_through()  // Credential{class "key_mismatch", ..}.class() == "key_mismatch"
  // queue.rs
  #[test] fn retry_at_credential_classes()   // key_mismatch → now+15m at reconcile 10m; token_mint_failed attempts 0 → now+60s
  // tests/engine_github.rs
  #[tokio::test] async fn lanes_per_credential()
      // FakeCreds: acme/a → App 7, acme/b → Env; a's POST 403 retry-after 120 → SecondaryLimit;
      // a second call on acme/a sends nothing; a call on acme/b is sent (stub saw 2 POSTs)
  #[tokio::test] async fn budget_per_credential()
      // lane A's share used up → BudgetCapped on acme/a, acme/b still sent
  #[tokio::test] async fn observed_with_is_resolved_label()
      // observe_repo on acme/a → every snapshot.observed_with == "app:installation/7"
  #[tokio::test] async fn credential_error_is_named_class()
      // FakeCreds Err(KeyMismatch) → ObserveError::Credential{class "key_mismatch"}, Display
      // names the key id; stub saw 0 requests
  #[tokio::test] async fn unauthorized_reports_to_credentials()
      // 401 → InvalidCredential{credential "App"}; FakeCreds recorded report_unauthorized(App 7)
  #[tokio::test] async fn concurrency_is_bounded_per_lane()
      // concurrency 2: 5 parallel on acme/a and 5 on acme/b → stub max in flight ≤ 4, each lane ≤ 2
  ```
- [ ] **Step 2: Run** `cargo test --lib delivery::engine` and
  `cargo test --test engine_github --test engine_observe --test engine_shadow`.
  Expected: FAIL.
- [ ] **Step 3: Implement.** Move `CredState` under `Lane`; `Reservation` borrows the lane.
  `map::to_snapshot` takes the label that `graphql` returns.
- [ ] **Step 4: Run** the same commands. Expected: PASS.
- [ ] **Step 5: Commit** `feat: engine reads with the resolved credential, one lane each`

### Task 10: Wire the resolver into the server, the poller and Merge PR; docs

**Files:**
- Modify:
  - `src/http/mod.rs`: add a `credentials: Option<Arc<CredentialResolver>>` field;
    `AppState::new` builds the resolver; add `adopt_stored_credentials`.
  - `src/main.rs`: serve-mode binding, adoption, the first sync before the poller, the
    refresh task, startup lines.
  - `src/delivery/github/client.rs`: `GhError::Credential(CredentialError)` replaces
    `Credentials`; `MergeRefused::Forbidden { credential, permission }`;
    `MergeRefused::NoMergeToken` text; `merge_token` uses `resolve` and keeps the source;
    `can_merge` uses `source_for`.
  - `src/service/delivery/merge.rs`: the `MergeError::NoCredential` text and
    `refusal_hint`.
  - `src/service/delivery/review_rounds.rs:274`: the no-write-credential note.
  - `src/settings.rs`: the `delivery.retarget_stacked` help says "a write credential (the
    GitHub App or a merge token)".
  - `src/ui/actions.rs:749`: the "source is off" text.
  - `src/delivery/engine/shadow.rs` and `src/main.rs`: the "no GitHub credential" wording.
  - Docs: `docs/configuration.md`, `docs/delivery.md`, `docs/security.md`,
    `docs/architecture.md`, `docs/deploy/backup.md`, `docs/web-ui.md`.
- Test: `tests/github_client.rs`, `tests/ui/delivery.rs` (or the module that holds the merge tests), `tests/engine_shadow.rs`, new `tests/credentials_wiring.rs`

**Interfaces:**
- Consumes: everything above.
- Produces:
  ```rust
  // http/mod.rs
  /// This scope's credential resolver; None when no GitHub credential can exist (no env
  /// token, no env App, no AXL_SECRET_KEY).
  pub credentials: Option<Arc<CredentialResolver>>,
  impl AppState {
      /// Reads the stored credentials once. When `github` is None and a stored App or PAT
      /// exists, installs the resolver with with_github(resolver, merge). When `merger` is
      /// None and a stored App or stored merge PAT exists, installs the merge provider.
      pub async fn adopt_stored_credentials(self) -> Self;
  }
  // client.rs
  #[error("GitHub refused the merge (403): {}", permissions::missing_message(.credential, .permission.as_deref(), "this repository"))]
  Forbidden { credential: String, permission: Option<String> },
  #[error("no merge credential for this repository")]
  NoMergeToken,
  ```
- `AppState::new` rules:
  - It builds `CredentialResolver::new(store, clock, api_url, PurposeTokens { read: token,
    merge: merge_token }, app, webhook_secret, secret_key)` when any of `token`,
    `github.app` or `secret_key` is set. The binding stays the default, `SignedState`.
  - It calls `with_github(resolver, merge)` when `token` or `github.app` is set. `merge` is
    `Some(resolver)` when `merge_token` or `github.app` is set, else `None`.
    `AXL_SECRET_KEY` alone does not set `merge`: it is already set on every server with
    delivery webhooks, so a token-plus-webhooks config keeps no `merger`, as today, until
    `adopt_stored_credentials` finds a stored App or merge PAT.
- `main.rs` (`serve`) order:
  1. Read `storage.list_scopes(None, 2)`. Exactly one active scope →
     `resolver.with_binding(Auto)` (rebuild `state.credentials` and the providers through
     `with_github`).
  2. `state.adopt_stored_credentials().await`.
  3. With an App: run `ForgeCredentialService::sync_installations` once (15 s timeout, a
     failure is logged), then spawn `run_refresh`.
  4. `start_github_poller` and `start_engine_shadow`.

  It prints `axl: GitHub credentials: <list>`, where the list holds `App <id> (env|stored,
  <n> installations, binding auto|signed state)`, `stored tokens: read, merge` (the ones
  present), `env: AXL_GITHUB_TOKEN, AXL_GITHUB_MERGE_TOKEN` (the ones set), or `none`. It
  never prints the key or token text. When the stored-PAT tier has rows but no key, it adds
  `stored tokens: present but AXL_SECRET_KEY is not set`.
- `refusal_hint`:
  - `Forbidden` → "give that credential the permission, or set delivery.write_credential to
    pat for this project."
  - `NoMergeToken` → "install the GitHub App on this repository, store a merge token, or set
    AXL_GITHUB_MERGE_TOKEN."

  `MergeError::NoCredential` → "Merging from the UI needs a write credential: the GitHub App
  installed on this repository, a stored merge token, or AXL_GITHUB_MERGE_TOKEN."

- [ ] **Step 1: Write the failing tests:**
  ```rust
  // tests/credentials_wiring.rs
  #[tokio::test] async fn app_state_env_only_unchanged()
      // config token only → state.github read source_for == Env "AXL_GITHUB_TOKEN"; merger None;
      // state.credentials Some
  #[tokio::test] async fn app_state_without_credentials_is_off()    // nothing set → github None, credentials None
  #[tokio::test] async fn app_state_defaults_to_signed_state()      // env app → credentials.binding() == SignedState
  #[tokio::test] async fn app_state_with_env_app_merges()           // env app → merger Some
  #[tokio::test] async fn adopt_stored_credentials_turns_source_on()
      // AXL_SECRET_KEY only → github None; put a sealed pat/read; adopt → github Some, read → StoredPat
  #[tokio::test] async fn secret_key_alone_adds_no_merger()
      // token + AXL_SECRET_KEY, nothing stored → merger None after adopt; store a merge PAT,
      // adopt again → merger Some
  #[tokio::test] async fn poller_reads_with_app_token()
      // env app + bound account for acme/web; one poller cycle → stub saw Authorization
      // "Bearer ghs_x" on the PR read, not the env token
  // tests/github_client.rs
  #[tokio::test] async fn merge_forbidden_names_credential()
      // merge 403 + x-accepted-github-permissions "contents=write" →
      // Forbidden{credential "AXL_GITHUB_MERGE_TOKEN", permission Some("contents=write")};
      // Display contains "Contents: write"
  #[tokio::test] async fn merge_credential_error_is_named()
      // resolver with a mismatched stored merge row → MergeRefused::Gh(GhError::Credential(KeyMismatch{..}));
      // Display names the stored merge token; stub saw 0 requests
  #[tokio::test] async fn can_merge_does_not_mint()
      // env app + bound account → can_merge true; stub saw no access_tokens POST
  // tests/engine_shadow.rs
  #[tokio::test] async fn shadow_reads_with_app_label()
      // env app + bound account → snapshot credential "app:installation/7"
  ```
  Update the existing merge and UI tests whose expected text names `AXL_GITHUB_MERGE_TOKEN`.
- [ ] **Step 2: Run** `cargo test --test credentials_wiring --test github_client --test engine_shadow --test ui`.
  Expected: FAIL.
- [ ] **Step 3: Implement** the wiring and the text changes.
- [ ] **Step 4: Write the docs.**
  - `docs/configuration.md`:
    - New rows next to the `AXL_GITHUB_*` rows:
      - `AXL_SECRET_KEY` (existing row): it now also seals stored GitHub tokens and the
        stored App secrets (same XChaCha20-Poly1305 seal). Unset means storing a credential
        is refused, and stored credentials report `no_secret_key`. Another key makes stored
        credentials report `key_mismatch` until each is stored again, as webhook secrets
        already need a new secret;
      - `AXL_GITHUB_APP_ID` and `AXL_GITHUB_APP_PRIVATE_KEY` (set together; they override a
        stored App; PEM, with literal `\n` accepted);
      - `AXL_GITHUB_WEBHOOK_SECRET` (read now, used by webhooks later; overrides the stored
        one).
    - `AXL_GITHUB_TOKEN`, `AXL_GITHUB_MERGE_TOKEN` and `AXL_ENGINE_SHADOW` become the
      fallback after an App or a stored token. Add the `delivery.write_credential` setting.
  - `docs/delivery.md`: a "GitHub credentials" section covering the order per repo and
    purpose, no fallback after a failure, the error names, `delivery.write_credential`, the
    bot identity, and single-scope auto-binding versus the signed install `state`.
  - `docs/security.md`: stored GitHub credentials (sealed with XChaCha20-Poly1305 under
    `AXL_SECRET_KEY`, with credential AAD and a `key_id`, write-only,
    wiped on revoke, RLS per scope, purged with the scope).
  - `docs/architecture.md`: the `forge` store area, `delivery::secrets`, `github::app` and
    `github::resolver` in the components table, and `forge` in the "Stores" areas list.
  - `docs/deploy/backup.md`: archives carry `forge_credentials` sealed values only; a
    restore under another `AXL_SECRET_KEY` needs each token stored again (as for webhook
    secrets).
  - `docs/web-ui.md`: the Merge PR credential wording, and the new setting in the settings
    list.
- [ ] **Step 5: Run** the Step 2 tests, then the full gate: `cargo fmt --check`,
  `cargo clippy --all-targets --features pg-tests -- -D warnings`, `cargo test`, the
  pg-tests line, and `bash tests/helm.sh` (no chart change; the new env vars go through
  `extraEnv`). Expected: PASS.
- [ ] **Step 6: Commit** `feat: resolve GitHub credentials per repo for the poller, Merge PR and engine`

---

## Spec decisions this plan makes (for the reviewer)

- **One key, one cipher (owner decision A).** Forge credentials are sealed with the
  existing `delivery::seal` (XChaCha20-Poly1305) under `AXL_SECRET_KEY`, with credential
  AAD and a `key_id`. Replacing `AXL_SECRET_KEY` now needs both the webhook secrets and the
  stored credentials set again.
- **`ring` only for the App's RS256 JWT.** `ring` 0.17.14 is already compiled into the
  binary through rustls, so RS256 adds no crate to `Cargo.lock`. `jsonwebtoken` would add
  several and pull in its own crypto backend; `chacha20poly1305` has no RSA.
- **The sealed value is base64 `TEXT`, not `bytea`/`BLOB`.** The `axl move` archive has no
  bytes column type, and §6 asks archives to carry it.
- **The AAD binds forge, host, kind and purpose, not scope or row id,** so a moved row still
  opens under the same key, and a row copied into another slot does not.
- **App secrets are one `kind = app`, `purpose = any` row** whose plaintext is a JSON
  object. The App ID is inside the sealed value, as call 3 lists it among the secrets.
- **Selection is per (repo, purpose):** the tier is the first that is configured and covers
  the repo. "No silent fallback" applies after a tier is chosen.
- **A stored PAT marked `invalid` stays chosen,** so its repos fail with "GitHub rejected
  stored read token …abcd; store a new one" until the owner stores a new token. Axle does
  not quietly switch to the env PAT.
- **Installations no App can mint for are not chosen.** Accounts that exist while no App is
  configured are ignored, so removing the App config is an intentional switch to PATs.
- **Unbound installations on hosted servers are not stored.** Call 1 forbids a new unscoped
  table. `sync_installations` returns them in `SyncReport.unbound` and logs them, and
  `axl github status` (DE 6/8) shows them.
- **The install callback route waits for DE 5/8.** DE 2/8 ships `install_state::sign` and
  `verify` and `ForgeCredentialService::bind_installation`. DE 5/8 mounts the callback
  next to `/v1/forge/{forge}/webhook`, where the deployment-level router of call 1 is
  built.
- **No admin route in this step.** §7 puts storing through the CLI and the server's admin
  endpoint. DE 6/8 adds that route over `ForgeCredentialService`, which this step builds
  and tests.
- **Stored-only credentials are adopted at startup.** A server that starts with only
  `AXL_SECRET_KEY` turns the GitHub source on when it finds a stored App or PAT. Storing
  the first credential into a running server takes effect at the next restart, until DE
  6/8's admin route starts the source in process. An App row stored while the source is
  already on reloads without a restart (call 3), through `invalidate` and
  `APP_CACHE_TTL`.
- **The old poller's error classification is unchanged.** It still reads a permission 403
  as a secondary limit. Only the merge path names the credential and the permission. The
  engine already classifies 403s correctly, and cutover (DE 7/8) retires the old reads.
- **The bot identity is exposed (`CredentialResolver::identity`) but not consumed yet.**
  The review rules' author exclusion uses it in DE 3/8.

## Decisions on the open questions (owner, 2026-12-09)

1. **Key:** reuse `AXL_SECRET_KEY` and its XChaCha20-Poly1305 seal for forge credentials
   (option A). No `AXL_SECRETS_KEY`, no AES-GCM.
2. **App-authored `@codex review` requests:** wire it as planned. Before installing the App
   on a repo that runs review rounds, check that Codex answers an App-authored request. If
   it doesn't, set `delivery.write_credential = pat` for that project, and DE 3/8's
   `ReviewService` declares which identity its trigger needs.
3. **The override is per project:** `pat` wins when any project of the repo sets it. The
   values are `app` (default) and `pat`.
4. **Key rotation:** one key. Rows under another `key_id` report `key_mismatch` and are
   stored again.
5. **Routes:** DE 2/8 ships the install `state` primitives and the service, DE 5/8 mounts
   the install callback, and DE 6/8 mounts the admin store route.
