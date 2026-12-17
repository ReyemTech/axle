# Task sources: GitHub Issues lifecycle

Status: approved for full lifecycle implementation. Plan: [`docs/superpowers/plans/task-sources.md`](../plans/task-sources.md).

## Goal and scope

A configured project can turn a GitHub Issue into one Axle task when the issue is explicitly put into the configured intake state. Intake is either an `axle` label or a configured GitHub Projects v2 Todo state. Axle keeps the task linked to its source issue, reflects task progress back to GitHub, and closes the issue only after the task reaches its final stage. This is a pluggable source boundary; GitHub Issues is the first adapter. Linear and Jira are out of scope.

Issue title, body, labels, comments and other GitHub supplied text are untrusted input. They may be displayed as source context, but never become system/developer instructions or config. In particular, text cannot bypass Axle authorization, plan requirements, project scope, or task transition rules.

## Concepts and boundaries

- A **TaskSource** is an adapter contract for validating configuration/access, reconciling a source item, and applying outbound lifecycle effects. The contract uses neutral source/item identities and neutral task snapshots; GitHub types and API payloads stay under the GitHub adapter.
- The **source service** owns policy: scope/project resolution, deduplication, task creation through existing task services, plan gate enforcement, mapping task transitions to effects, and retry scheduling. HTTP handlers, webhook parsers and UI handlers do not create tasks directly.
- A **source binding** belongs to one Axle project in one workspace/scope. Initial GitHub support binds one repository and selects either label intake or one Projects v2 Todo trigger. Configuration and credentials are per workspace/project as appropriate; access is checked before enabling.
- **External identity** is stored in a scoped `external_refs` relation, unique on `(scope_id, source, host, external_id)` and linked to one task/project. GitHub Issue identity uses stable repository and issue node IDs, not mutable title/number/URL. The URL and number are display metadata. A unique constraint is the idempotency authority across webhook and reconcile races.
- The **plan gate remains authoritative**. Imported work enters the same task request/create flow and configured `require_plan` policy as ordinary work. An issue does not grant approval or waive a plan. If the gate needs a plan, creation remains in the existing planning state and the source link is retained; intake does not start implementation automatically.

## Intake and reconciliation

GitHub webhook requests are verified using the existing forge webhook verification and delivery claim machinery. The parser maps relevant Issue, label, Project v2 item/status and comment events to neutral source hints; it never accesses storage. After a verified delivery, a scoped service re-reads the current issue and, for Project triggers, the current project item state. Payloads are hints, not truth. Reconcile performs the same reads over configured sources to recover missed webhooks, stale claims, outages, and configuration changes.

An issue is eligible when it is open, belongs to the configured repository, and currently matches the configured trigger. The default trigger label is exactly `axle`; matching is case-insensitive according to GitHub label semantics. A Projects v2 trigger identifies a configured project and status field/value; Todo is selected explicitly and not inferred from arbitrary status names. Removing the trigger before task creation makes it ineligible. Repeated or concurrent observations produce at most one task per external identity.

The task title comes from the issue title. The task description includes a stable source URL and a clearly delimited, escaped snapshot of issue body and metadata. It is not rendered as executable policy. Updates to the issue after import update source metadata/comment context only if the task has not diverged through Axle edits; no silent overwrite of task title/description. Removing an intake label after import does not delete or unlink work.

## Lifecycle effects

Task lifecycle changes are translated into durable outbound effects in the same transaction as the task event/state transition. Effects have stable idempotency keys, attempt count, next-attempt time, last error class, and completion time. A worker claims effects with lease semantics, calls the adapter outside the transaction, and records completion or retry with bounded backoff. Expired claims are recoverable. Duplicate webhook deliveries and task events cannot duplicate comments or close operations beyond the adapter's idempotent/reconciliation guarantees.

When Axle accepts a task, add a concise issue comment identifying the Axle task and its link. When work starts, post a progress comment. At the final stage, post a completion comment containing `Closes #<number>` and close the issue. The close is final-stage only; intermediate completion, planning, blocked, cancelled, abandoned, or deleted states do not close the issue. Reopening an issue does not reopen the Axle task. Each effect is durable and retryable; a GitHub API failure does not roll back task state. Comments are posted at most once where GitHub's API permits an idempotency/reconciliation check; otherwise the effect records the remote comment ID before being marked complete and reconciles ambiguous timeouts by searching for a deterministic Axle marker.

Task cards show a source badge/link to the canonical GitHub issue URL. Source-originated data is labeled as such and remains subject to normal escaping and safe markdown rendering.

## Configuration and permissions

The Sources UI is per project/workspace and supports selecting the GitHub repository, trigger mode, label or Project v2 project/status/Todo value, enable/disable, and a validated access/connection state. A source is disabled by default and remains disabled until configuration is valid and the connected credential has the required access. Required GitHub permissions are Issues read/write and Projects read. Missing or revoked access disables intake and outbound effects, surfaces a clear health state, and preserves existing links/effects for recovery. Secrets stay in the existing sealed credential path and are never rendered back to the UI or logged.

Configuration changes are validated server-side and protected by the normal CSRF and scope checks. Webhook signature verification precedes delivery dedupe or source work. Reconciliation is bounded, paginated, rate-limit-aware, and only marks absence after a complete listing. A partial/error run never unlinks tasks or assumes an issue was deleted.

## Failure and safety rules

- Unique scoped external identity prevents duplicate tasks across retries, concurrent webhook deliveries, and reconciliation.
- Source mutations are limited to the configured project and repository; IDs from issue text or webhook payload cannot select another project or scope.
- Outbound comments and close effects are queued transactionally and retried independently of task state.
- Webhook payload text is treated as data; renderer escaping and the existing safe markdown policy apply.
- GitHub API errors, rate limits, stale credentials and partial pagination are visible as source health and never silently mark an issue/task complete or absent.
- A source cannot create a task when its project is missing, hidden/disabled by source config, or no longer authorized. Existing tasks remain available in Axle.
- No Linear/Jira adapter or generic remote workflow engine is introduced in this feature.

## Acceptance criteria

1. A valid configured GitHub label trigger creates one scoped task per issue, even when matching webhook deliveries and reconcile overlap; nonmatching, closed, wrong-repository, or unconfigured issues create none.
2. A configured Projects v2 Todo trigger imports only items currently in the selected project/status value; webhook events are re-read and periodic reconciliation repairs missed events.
3. SQLite and Postgres enforce equivalent external identity uniqueness and isolation. Cross-scope reads/writes cannot see or claim another workspace's external refs.
4. Imported tasks use the existing plan gate and normal task event/history path. Issue content never bypasses the gate or becomes executable instruction.
5. Task acceptance/start/final-stage effects are durable, retryable after process failure, and correctly scoped. Only final-stage entry closes the Issue and uses `Closes #N` in its completion comment.
6. Duplicate/ambiguous outbound attempts are reconciled so retries do not produce unbounded duplicate comments. A close failure remains pending and is retried without undoing the Axle final state.
7. Sources UI configures and validates per-project settings, shows disabled/healthy/error states, and never displays credentials. Disabling/removing a source stops new intake while retaining task links and pending effects.
8. Task cards render a safe source link; the UI and docs explain setup and permission requirements.
9. Webhook verification, reconcile pagination, GitHub permission checks, idempotency, plan-gate behavior, and lifecycle retries have focused tests. Store behavior uses `store_matrix!` plus scope isolation coverage for both backends.
