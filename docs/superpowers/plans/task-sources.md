# Task sources implementation plan

**Goal:** Implement the approved GitHub Issues source lifecycle described in [`../specs/task-sources.md`](../specs/task-sources.md). Do not implement Linear or Jira.

**Architecture:** Neutral source identities and lifecycle policy live in source service/store modules. GitHub-specific parsing, API reads/writes and permission checks live in a GitHub Issues adapter. Webhook delivery verification remains in the existing forge webhook path; reconciliation repairs gaps. External refs provide scoped uniqueness. Outbound lifecycle work is persisted transactionally and executed by a retrying worker.

## Constraints

- Preserve service/store boundaries; handlers only verify/route/request service work.
- Add identical SQLite and Postgres semantics, scoped RLS/triggers, metered/pausing delegates, archive/purge handling where required, and store matrix/isolation tests.
- Use a paired timestamped migration filename (`YYYYMMDDHHMM_...`) for any schema change; never depend on a parallel pending migration.
- Preserve the current plan gate and task history semantics. Source text is untrusted.
- Keep source disabled until repository/configuration and credential permissions validate.
- Document user-visible behavior and permissions in CLI/configuration, web UI, and architecture docs during implementation.

## Stages

### 1. Neutral model and persistence

- Define neutral source/config/item/ref/effect types and source health outcomes.
- Add scoped project source configuration and `external_refs` with unique `(scope_id, source, host, external_id)`, task/project composite references, timestamps, canonical URL and adapter metadata.
- Add durable outbound effect rows with stable keys, lease/attempt/retry/completion fields and safe error classes.
- Add Store trait, both backends, metered and pausing delegates, migration, scope guards/RLS, archive/purge treatment, and task/project read models needed by UI.
- Add store matrix tests for uniqueness/race-safe insert, scoped lookup, effect leasing/expiry/retry/completion, and archive/purge/isolation behavior.

### 2. Source service and plan-gated import

- Implement source service orchestration: validate binding, resolve project/repository, idempotently claim external ref, invoke the existing task creation path, and retain ref when the plan gate places work in planning.
- Ensure source import uses standard task event/history and authorization rules; no direct SQL task creation path that bypasses service rules.
- Add tests for duplicate/concurrent intake, plan-required and plan-not-required paths, changed source content, disabled source, wrong project/repository and cross-scope IDs.

### 3. GitHub Issues adapter and secure webhook intake

- Implement GitHub adapter for issue fetch, label trigger, Projects v2 project/status/Todo selection and relevant event-to-neutral-hint parsing.
- Reuse verified webhook delivery handling. On verified hints, re-read current GitHub state before import; do not trust payload body/state as final.
- Check Issues read/write and Projects read access before enablement; leave source disabled on missing permissions or invalid config.
- Add bounded, paginated, rate-limit-aware reconciliation. Only a complete successful scan can confirm current matching state; partial scans preserve existing refs/tasks.
- Test invalid signature rejection before processing, duplicate delivery, API failures, permissions, pagination/incomplete scans, stale/missing webhook repair, label and Project trigger variants.

### 4. Retryable lifecycle effects

- In task transition service, enqueue deterministic effects in the same transaction as accepted/start/final-stage transitions.
- Add a worker that claims effects with lease expiry, performs GitHub operations outside transactions, and records success or bounded-backoff retry. Recover abandoned claims.
- Post accepted and started comments. At final-stage entry, post completion comment with `Closes #N` and close the issue. Do not close on intermediate, cancelled, blocked, abandoned or deleted states.
- Reconcile ambiguous comment timeouts using deterministic markers and persist remote comment IDs. Ensure duplicate task events do not multiply effects.
- Test transaction atomicity, worker restart/expired claims, rate limits, transient/permanent errors, ambiguous timeout and final-stage-only close.

### 5. Configuration UI, source links, and documentation

- Add project Sources UI for repository, trigger type/settings, enablement and access validation/health. Apply CSRF, scope checks and existing UI components/design tokens.
- Add source link/badge to task cards and task detail, with escaped URL and source-origin metadata.
- Update `docs/configuration.md`, `docs/web-ui.md`, `docs/mcp-tools.md` if relevant API behavior changes, `docs/architecture.md`, and security/permissions guidance.
- Add UI tests for setup, invalid permissions, disablement, source link rendering and safe source content. Verify light/dark themes, narrow layouts and accessibility labels.

### 6. Integration verification and cutover

- Verify webhook and reconcile behavior against GitHub API stubs, all store matrix/isolation tests, task transition tests, UI tests, and migration tests.
- Run formatting, targeted checks/tests during development, then repository lint and the relevant full test suite as required by the implementation task.
- Review failure recovery, source disablement, rate-limit behavior, and task plan-gate flows before enabling any source in production.

## Likely implementation files

Exact module placement should follow current tree when implementation starts.

- `src/store/mod.rs`, `src/store/{tasks,projects,task_sources}.rs`, `src/store/{sqlite,postgres}/...`, `src/store/metered.rs`, `tests/common/pausing_store.rs`
- `migrations/sqlite/`, `migrations/postgres/`, `src/store/migrate.rs` purge/archive registries
- `src/service/task_sources.rs`, existing task creation/transition services, and a GitHub Issues adapter alongside `src/delivery/github/` or `src/service/forge_*`
- `src/http/forge.rs` and webhook parser/route modules; server worker startup/reconcile wiring
- `templates/` and project/task UI modules under `src/ui/`; `tests/store_task_sources.rs`, scope isolation tests, and `tests/ui/` modules
- `docs/configuration.md`, `docs/web-ui.md`, `docs/architecture.md`, and security/API docs as applicable

## Verification checklist

- [ ] Both backend schemas match; migration version/name checks pass.
- [ ] Store matrix and scope isolation tests prove scoped unique refs and recoverable effect claims.
- [ ] Integration tests prove webhook plus reconcile idempotency and incomplete-scan safety.
- [ ] Tests prove source text cannot waive plan gate or cross authorization/scope boundaries.
- [ ] Lifecycle tests prove durable accepted/start/final effects and final-only issue closure.
- [ ] UI tests cover configuration, access validity, disablement, source links and safe rendering.
- [ ] Docs describe permissions, setup, retry/health behavior and scope.
