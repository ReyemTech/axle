# Spec: Task Sizing and Agent Fit

## Objective

Give task creators a consistent way to estimate the work, and help claimers select agents whose declared capabilities fit that work. The estimate is an XS/S/M/L/XL planning signal; it is not a promise of duration, a concurrency limit, or an agent eligibility rule. Existing task eligibility rules and explicit task requirements remain hard gates. Capability fit is a soft ranking signal with aging and a show-all escape hatch so a task cannot disappear indefinitely from otherwise eligible agents.

The system must work across MCP, HTTP, UI, autonomous pickup, and both SQLite and PostgreSQL stores. It must preserve existing task behavior for existing records and must not collect hardware or model information implicitly.

## Decisions and assumptions

- Size values are ordered `XS < S < M < L < XL`; they are deliberately coarse and do not map to hours or lines of code.
- A creator provides an initial estimate using the rubric below. A later estimate change records who changed it, when, and a concise rationale; history is append-only.
- Task requirements are explicit, structured declarations. They and existing project, scope, session, status, and authorization checks determine eligibility. A failed requirement excludes an agent from claiming.
- Agent capability profiles are editable declarations, not inferred observations. Capability states distinguish `unknown` from `incapable`; unknown is not a hard failure.
- Fit ranking can affect recommendation/order, never access or eligibility. Every eligible task remains reachable through a visible show-all path, and aging reduces ranking penalties over time.
- `work.max_parallel_builds` continues to mean the host's concurrent build/session limit. It is not repurposed as capacity, task size, or model/hardware score.
- No CPU, RAM, GPU, benchmark, model name, or other hardware data is collected or transmitted by default. Any future opt-in hardware declaration requires a separate design and consent flow.

## Size rubric

Use expected scope, uncertainty, and coordination burden together. Estimate the whole task as currently described, not the agent's speed.

| Size | Guidance |
|---|---|
| XS | One small, bounded change with a clear answer; usually one function or a narrowly scoped doc/config edit. |
| S | One focused change with limited edge cases; usually one or two closely related files. |
| M | A complete feature slice or change across a few related components with known dependencies and test coverage. |
| L | Multiple interacting components, significant edge cases, or meaningful migration/compatibility work; should usually be decomposed. |
| XL | Broad, uncertain, or multi-subsystem work; should be split into independently reviewable tasks unless splitting would destroy the objective. |

File counts are hints, not thresholds. A task creator records a short estimate rationale, especially for L/XL. Before work begins, a creator or maintainer may revise the estimate when scope changes or new information materially changes expected effort. Revision does not rewrite earlier events. A worker's completion is not by itself evidence that the estimate was wrong; calibration can be evaluated later from anonymized/aggregate task history without collecting machine data.

## Semantics

### Hard gates

Claim eligibility is the conjunction of today's existing claim checks and explicit requirements. Requirements may declare needed tools, languages, repository/domain knowledge, or other named capabilities. A declared `incapable` state fails that requirement. A missing or `unknown` declaration does not fail eligibility; it contributes no positive match and may lower the fit score. Requirements are validated, bounded, and visible before claim. Size is never a gate.

### Soft fit ranking and starvation protection

Among eligible tasks, rank better-matching capability profiles ahead of poorer/unknown matches. Ranking should be deterministic for the same state and use a documented score or ordered buckets; it must not change claim authorization. Apply a bounded aging adjustment based on task age so a task with a low fit score gains rank over time. A show-all action/parameter exposes all otherwise eligible tasks regardless of fit. The ordinary view must communicate that some eligible tasks are lower-fit, and show the count and reason category without exposing private profile details. The exact score weights and aging interval are configuration/constants to be settled during implementation and pinned by tests; they must ensure fit can never permanently suppress an eligible task.

### Declarative agent profile

Profiles are editable by an authorized agent owner or project administrator. Entries use stable capability identifiers with a state (`capable`, `incapable`, `unknown`/unset) and optional user-authored evidence/note. The default profile is empty/unknown. There is no silent probing or collection. Profile visibility follows existing project/agent access control; task creators see only the fit explanation needed for routing, not unrelated profile notes.

## API and data model

The implementation should extend the existing task and agent APIs rather than introduce a parallel task system.

- Task data gains `size` (enum XS/S/M/L/XL), structured `requirements`, and estimate rationale/current revision metadata. API serialization returns size and requirements. Existing API clients may omit the new fields.
- Task creation accepts optional size, rationale, and requirements. If omitted, use a documented compatibility default (`M`) and a neutral system rationale/source marker; do not make old requests fail.
- Task edit accepts a size change only with a non-empty rationale. A requirements edit is separately validated and follows the existing task edit authorization/history rules.
- Estimate changes append a task event containing prior size, new size, actor, timestamp, and rationale. Existing task event history is not rewritten.
- Agent profile read/update endpoints and MCP tools expose the same validated profile model. Updates are scoped to the resolved agent and authorized project context; identity remains derived from session headers, never accepted as a caller-controlled identity argument.
- Task list/claim recommendation responses may include fit category and a short explanation. Do not expose raw private profile notes.
- If persistent fields are added, add paired SQLite/PostgreSQL migrations with the same timestamped filename, shared store types, both backend implementations, trait delegation, and pausing-store support as required by repository conventions.

Exact endpoint/tool names and enum wire casing should follow existing conventions and be fixed before implementation. Unknown enum values from older/future clients must be rejected as validation errors, not silently coerced.

## Task creation, edit, and claim behavior

1. Parse and validate creator estimate, rationale, and requirements at the service boundary for every caller.
2. Store task size and requirements atomically with the new task. For legacy callers, apply default size M and empty requirements.
3. On estimate revision, append an event in the same transaction as the current value update. Reject a no-op size revision or missing rationale.
4. Preserve all existing claim gates. Evaluate explicit requirements against the claimant's declared profile; `incapable` blocks, `capable` satisfies, unknown/unset remains eligible but scores lower.
5. Compute fit only after eligibility. Fit can reorder discovery/recommendation but cannot bypass guarded claim transitions, project/scope checks, reservations, or current eligibility.
6. Autonomous pickup uses the same hard requirement checks and fit ordering, while retaining existing wake/session and host busy-limit checks. It must not strand work solely due to size or poor fit.

## Compatibility and migrations

- Existing task rows migrate to size M, empty requirements, and a system/default estimate source. Existing tasks remain claimable under current rules.
- Existing create/edit/list/claim clients continue to work when omitting new fields. Responses add fields without removing or changing existing fields.
- Rolling upgrades must tolerate old clients and databases following the project's migration policy. Both backends have identical semantics and migration versions/names.
- Existing `work.max_parallel_builds` behavior and settings key remain unchanged.
- No historical task-event rewrite. Any backfill is deterministic and limited to the new fields.

## Privacy and security

- Do not collect hardware/model data through hooks, bridge headers, install flows, environment inspection, or background probing.
- Accept only explicit profile declarations and expose edit controls with clear ownership.
- Validate capability identifiers, list sizes, note lengths, and requirement counts at service boundaries; prevent unbounded payloads and arbitrary metadata injection.
- Keep profile details behind existing project/agent authorization. Do not return notes to task creators or unrelated agents.
- Audit estimate changes through append-only task events. Profile changes should follow the repository's existing audit/event conventions without recording secrets.
- Fit scores are advisory and must not weaken authorization, claim race safety, or access control.

## UX

- New-task UI offers the size select, concise rubric help, a rationale field, and structured requirement controls with clear optional/required distinctions.
- Task detail and edit UI show current size and rationale, and make estimate history inspectable.
- Task lists communicate size as a planning label and fit as a separate routing hint. Size and fit must not be conflated.
- Agent settings expose an editable capability profile and mark unset values as unknown. Never imply automatically detected hardware/model facts.
- A show-all control exposes eligible lower-fit tasks. Explain that fit is advisory and show a compact fit reason without leaking private profile notes.
- Follow `DESIGN.md`: accessible labels, keyboard use, light/dark themes, no color-only meaning, existing density patterns.

## Acceptance criteria

1. A new task can carry each size and validated explicit requirements through MCP, HTTP, UI, storage, and task reads.
2. Legacy create callers and existing rows resolve to M with no requirements and remain usable.
3. Estimate revisions require rationale and append immutable prior/new values, actor, and timestamp.
4. `incapable` explicit requirements fail claim; `capable` satisfies them; unknown remains eligible and receives lower fit than a capable match.
5. Existing eligibility checks remain hard gates and fit never grants claim access.
6. Fit ordering is deterministic; aging improves older low-fit tasks; show-all includes every task that passes hard gates.
7. Autonomous pickup respects hard requirements, fit ordering, existing wake/session policy, and `work.max_parallel_builds` unchanged.
8. Profile data is explicitly declared, editable only by authorized actors, and not populated from hardware/model probes.
9. SQLite and PostgreSQL produce equivalent outcomes; migrations are paired and history remains append-only.
10. UI and API docs explain the rubric, fit semantics, default, profile privacy, and show-all behavior.

## Acceptance test strategy

- Store matrix tests for defaults, requirement evaluation inputs, estimate revision history, and concurrent guarded claims where relevant.
- Service tests for hard-gate precedence, unknown versus incapable, authorization, rationale validation, and deterministic fit/aging/show-all behavior.
- API/MCP/UI tests for legacy payload compatibility, new task fields, profile editing/visibility, validation errors, and show-all access.
- Autonomy tests showing fit changes ranking but does not bypass host limits or other existing gates.
- Migration tests confirm both backends have matching versions and existing tasks backfill to M.
- Privacy tests assert no hardware/model fields are accepted implicitly or emitted by default.

## Failure modes

- Invalid size, requirement identifier, or oversized profile: reject with a validation error and leave state unchanged.
- Missing rationale on estimate change: reject without changing size or appending an event.
- Unknown capability: keep task eligible and explain reduced/uncertain fit; never treat it as incapable.
- Fit calculation unavailable or malformed legacy profile: fall back to neutral/unknown ranking while preserving hard gates and show-all.
- Profile storage/API outage: do not silently infer data; operate with unknown fit where safe, and preserve explicit requirement failures only when the profile state is definitively incapable.
- Stale recommendation race: guarded claim rechecks all hard gates at claim time; ranking never guarantees a claim.

## Boundaries

- Always preserve existing claim authorization and host concurrency behavior; use append-only estimate history; keep unknown distinct from incapable.
- Ask for a separate design before adding automatic hardware/model collection, opaque scoring based on benchmarks, or new concurrency policy.
- Never use task size as an authorization gate or silently make hardware-derived profile declarations.

## Open implementation choices

- Final capability identifier catalog and whether requirements support any/all groups.
- Exact fit weights, aging curve/interval, and list presentation threshold.
- Whether fit ranking is part of general task list ordering, a dedicated recommendation view, or both.
- Exact MCP/HTTP names and estimate event schema, aligned with current API conventions.
