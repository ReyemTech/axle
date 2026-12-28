# Backlog and project docs

Task `axl-04f8f79c`. Design only; two parallel PRs follow, then a contract step (see [PR breakdown](#pr-breakdown)).

## Intent

The owner wants to bring whole project roadmaps into Axle without spending tokens on
building them yet. The first case is `mcp-canada`: its GSD `.planning/` tree (ROADMAP.md,
PROJECT.md, STATE.md, research, phase plans) exists only on one machine, `creed`,
uncommitted. Not every project should carry its planning in its repository, but the planning
must live somewhere every machine and agent can reach.

Two things are missing today:

1. **A place to hold work that must not start.** Every task Axle knows is either waiting
   for an agent (`open`) or already someone's. Creating a roadmap's tasks today means agents
   are woken for them, autonomy picks them up, and `task_claim next` hands them out.
2. **A place for a project's long documents.** Findings are short notes (2,000 characters).
   Task bodies and plans belong to one task. A roadmap belongs to the project.

Success: the `mcp-canada` roadmap sits in Axle, visible and ordered, its documents readable
from any machine, and no agent spends a token on it until the owner says so.

## Goals

- A `backlog` task status that no agent can claim, be woken for, or be offered.
- Two owner actions: **Plan this** (one planning-only claim; the approved plan stays with
  the task, which goes back to the backlog) and **Start** (the task becomes ordinary,
  sanctioned work).
- Agents can create backlog tasks in bulk (`task_create` with `backlog: true`), as epics
  (parent tasks) with children, with `blocked-by` links.
- A Backlog page (per project and all projects), ranked by the owner, grouped by epic, off
  the board, with a counter in the nav.
- A `doc` kind in the findings store: a named, long, versioned, searchable Markdown
  document per project, written by agents and read on request.
- Backlog tasks link to the docs they come from.
- The `mcp-canada` import needs no import format: an agent on `creed` does it with the MCP
  tools.

## Non-goals

- A roadmap view of phases and their progress. Later project; see [Future work](#future-work).
- Epic-gated release auto-merge. Later project; see [Future work](#future-work).
- A Markdown editor in the UI. Agents write docs; the owner reads them and iterates through
  agents. The design keeps the door open (see [Docs UI](#docs-ui)).
- An import format, a file upload, or a sync with a `.planning/` directory.
- Chunked embeddings for long docs.
- Diffs between doc versions.

## Anti-goals

These are failures, not omissions. Tests must pin each one.

- **Any path that lets an agent start building a backlog task without the owner's explicit
  action.** That includes a claim by id, `task_claim next`, `available_tasks`, a new-task
  wake, the wake queue, autonomy pick up and chain, an unblock announcement, and a plan
  approval that leaves the planner holding the task.
- **Any path that pushes a doc's body into a session that did not ask for it.** Not at
  SessionStart, not in `whoami`, not in the ranked `knowledge_list`, not in `task_get`.

## Approaches considered

### Backlog: a status, not a flag

A "held" flag on `open` tasks was rejected. Every path that hands out work would have to
check it, and one missed path breaks the anti-goal. The board would need a column or a
filter for held tasks.

A status inverts that. Every hand-out path in both backends is a positive list:

| Path | Where (SQLite; Postgres mirrors it) | Rule today |
|---|---|---|
| Claim by id | `store/sqlite/tasks.rs`, the claim `UPDATE` | `status = 'open'`, or a lapsed `claimed`/`planning`, or the caller's own held task |
| `task_claim next`, `available_tasks` | `claimable!` in `store/sqlite/tasks.rs` | `status = 'open'` or a lapsed claim |
| Wake queue | `store/sqlite/wake_queue.rs`: `queue_due`, `list_queued`, the reservation guard | `sanctioned = 1` and `status = 'open'` or a lapsed claim |
| Autonomy pick up and chain | `store/sqlite/autonomy.rs`: `autonomy_open_tasks` | `status = 'open'` or a lapsed claim |
| Unblock announcement | `store/sqlite/common.rs`, the freed-tasks query | `status = 'open'` |
| Queue-depth metric | `store/sqlite/metrics.rs` | `status = 'open'` or a lapsed claim |

A new status is outside all of them without touching them. `requested` already works this
way ("never claimable", moved to `open` by the owner's approval), so `backlog` follows an
existing pattern: `ClaimOutcome::AwaitingApproval`, `decide_request`, and
`TransitionRequest` with `from`, `to` and `sanctioned`.

**The cost of a status, found while reading the code:** `tasks.status` has a `CHECK`
constraint in both backends. SQLite cannot change a `CHECK`, so adding `backlog` rebuilds
the `tasks` table (as `0012_delivery` did). A rebuild is a marked migration
(`-- axl:rebuild`, `rebuild` in the file name), and an older `axl` refuses to start on a
database that has one. So the release that ships `backlog` cannot be rolled back without
restoring the database. This is honest: an older `axl` cannot parse a `backlog` row either.
The flag alternative would have been one additive column. The owner confirmed the status
with this cost: **the release that ships it cannot be rolled back without restoring the
database.** It is not an API or protocol break for agents: no tool, parameter or result
changes meaning, `backlog` is one more status value, and an older bridge or hook keeps
working against the new server. The migration carries `-- axl:rebuild <why>` and has
`rebuild` as a word in its file name; see [Migrations](#migrations).

### Docs: a `doc` kind in the findings store (A, chosen)

Findings already fold a note onto the open note with the same kind, first path and symbol,
keep the replaced text in `project_finding_events.previous`, hold an embedding per note, and
have a UI panel, `/v1/knowledge` and two MCP tools. A doc is the same thing with a longer
body and a name. The cost is one `CHECK` widening, a second body limit, and a rule that the
body is never listed.

- **B, a separate `project_docs` table.** Rejected: it duplicates history, search,
  embeddings, the UI panel and the purge and scope work every new scoped table needs
  (`scope_id`, both triggers, row-level security, the scope index, `PURGE_ORDER`).
- **C, the workspace git repository from the Registry design.** Rejected: it depends on
  Registry 2 and later, needs git access on every machine, and needs its own search index.

## Constraints

### Migrations

- Same versions and file names in `migrations/sqlite/` and `migrations/postgres/`, named
  `YYYYMMDDHHMM_name.sql` (UTC, when written). `tests/migrations.rs` checks this.
- **No new table.** Nothing here adds one, so there is no new `scope_id` column, trigger
  pair, row-level-security policy, scope index or `PURGE_ORDER` entry. New columns sit on
  tables that are already scoped.
- **Two `CHECK` widenings, both SQLite rebuilds:**
  - `tasks.status` gains `backlog`.
  - `project_findings.kind` gains `doc`.

  On Postgres each is `DROP CONSTRAINT` plus `ADD CONSTRAINT` (check the constraint's real
  name in the current schema; `0012_delivery` used `tasks_status_check`). On SQLite each is
  the create-copy-drop-rename procedure outside sqlx's transaction with foreign keys off
  (`-- no-transaction`, as `0012_delivery.sql` does), because both tables have inbound
  foreign keys. The new table carries every column and index the table has today (for
  `tasks`: everything added since `0012`, such as `rank`, and the unique `(scope_id, id)`
  index), and recreates both scope triggers (`<table>_scope_required`,
  `<table>_scope_fixed`); `tests/store_scope.rs` fails otherwise.
- Both files are marked `-- axl:rebuild <why>` and have `rebuild` as a word in their names.
  The Postgres files share the names, so they carry the marker too. Each rebuild gets a test
  like `harness_channels_rebuild_keeps_sessions`: seed, migrate, compare every row.
- **One rebuild per PR:** PR B carries the `tasks` rebuild and PR A the
  `project_findings.kind` rebuild. Each is a point an older binary cannot cross, so A and B
  ship in the **same release** (one such point, not two); hold the release PR until both
  are in.
- **Additive columns**, each its own migration so the rebuilds stay pure copies:
  - `tasks.plan_only` (`INTEGER NOT NULL DEFAULT 0` / `boolean NOT NULL DEFAULT false`), PR B.
  - `tasks.docs` (`TEXT NOT NULL DEFAULT '[]'`, a JSON array of doc names), PR B.
- `rank` is reused for the backlog order; no new column.
- Rollout: a running older pod keeps serving during the rollout but would fail to read a
  `backlog` row. No such row can exist until the new binary serves a `task_create` with
  `backlog: true`, so the window is the rollout itself. Say this in the PR body.

### Tests

- New store behaviour is a `store_matrix!` test, never SQLite-only. New test files are
  registered in their area root (`tests/areas/<area>.rs`); UI tests go in a module under
  `tests/ui/`.
- Run `binary(sqlite_scope_lint)` when touching store SQL: every scoped table in a
  statement needs its own `scope_id = ?1`.

### UI query budget

- The nav counter must not add a store call per page. The top bar's counts come from one
  shared snapshot (`ui::transport::PulseHub`, computed at most once a second and pushed to
  every tab); pages read `snap.pulse.clone()`. The backlog count is one more field of
  `Pulse`, computed in `pulse_with` with the existing `Store::count_tasks(&TaskFilter {
  status: Some(Backlog), .. })`: one indexed `COUNT` per snapshot, no new store method.
  Check the plan uses an index on both backends; add one in PR B's migration if it
  scans.
- The board reads tasks per status (`Labels::tasks_in`), so it never loads backlog rows.
  Add a test that a board render makes no task read for `backlog`.
- `bench_ui` counts store calls by method for `/ui/`, the board and Needs you. Re-run it
  and update its expectation for the one `count_tasks` in the pulse; nothing else may grow.
- The Backlog page reads its tasks in one `list_tasks` per project shown, and reads
  blockers, child counts and doc links in batch reads, never one store call per row.

### Docs to update

Each PR updates the user docs for what it changes, in the same change:

| PR | Docs |
|---|---|
| 1 | `docs/concepts.md` (status table, state diagram, new "Backlog" section, the plan gate, pick up and wake sections say backlog is excluded), `docs/mcp-tools.md` (`task_create`, `task_claim` errors, `task_list`, the task object), `docs/http-api.md` (`GET /v1/tasks` status values) |
| 2 | `docs/web-ui.md` (Backlog page, nav, task page actions, New task), `DESIGN.md` (Navigation, the backlog row, the quiet tab count), `PRODUCT.md` (surfaces, vocabulary) |
| 0 | Every page that names the area, the tools, the route or the settings: `docs/concepts.md`, `docs/mcp-tools.md` (new names, the two deprecated aliases, the tool count), `docs/http-api.md`, `docs/configuration.md` (new keys and env names, old ones marked deprecated), `docs/web-ui.md`, `docs/harnesses/claude-code.md`, `docs/embedding.md`, `docs/architecture.md`, `deploy/helm/axle/README.md`, and the tool count in `README.md`, `docs/README.md`, `AGENTS.md` |
| 3 | `docs/concepts.md` (Knowledge: docs), `docs/mcp-tools.md` (`knowledge_post`, `knowledge_list`, new `knowledge_get`, the tool count), `docs/http-api.md` (`/v1/knowledge`), `docs/web-ui.md` (Docs section and page), `docs/configuration.md` (embeddings: what is embedded for a doc), and the "25 tools" count in `README.md`, `docs/README.md`, `docs/architecture.md`, `AGENTS.md` |
| 4 | A new `docs/roadmaps.md` (how to bring a roadmap in), linked from `docs/README.md` |
| 5 | The same pages as PR A: the deprecated names are removed from them |

## Part 0: Findings become Knowledge

The owner chose the full rename over a second section under the old name. With docs in it,
the store holds more than findings, and the name agents and the owner see should say so. A
short note is still called a **finding**: it is one kind of knowledge, and a doc is the
other. So the area, the tools, the route, the settings and the modules are renamed; the
word for a note, its result fields and its tables are not.

It ships in PR A together with Docs (Part 2), which rewrites the same modules, so the
findings code is churned once; no other feature PR carries a rename.

### What is renamed

| Surface | Old | New | Old name during the alias release |
|---|---|---|---|
| MCP tools | `finding_post`, `finding_list` | `knowledge_post`, `knowledge_list` (and `knowledge_get`, also PR A) | Listed and working, as deprecated aliases |
| `/v1` | `/v1/findings`, `/v1/findings/summary` | `/v1/knowledge`, `/v1/knowledge/summary` | Served by the same handlers |
| Settings | `findings.embeddings_provider`, `_endpoint`, `_model`, `_region` | `knowledge.embeddings_*` | Still read; the new key wins |
| Environment defaults | `AXL_FINDINGS_EMBEDDINGS_PROVIDER`, `_ENDPOINT`, `_MODEL` | `AXL_KNOWLEDGE_EMBEDDINGS_*` | Still read; the new name wins |
| UI | **Findings** section of the project page | **Knowledge**, with **Findings** and **Docs** | The old anchor and URLs redirect |
| Installed text | `finding_*` in `src/install/instructions.md`, the skill text, the hook's SessionStart pointer | `knowledge_*` | Older installs keep their text; the aliases serve it |
| Code | `service::findings`, `store::findings` and both backends' `findings.rs`, `mcp::findings`, `ui::findings`, `http::findings`, `tests/findings_*.rs` | `…::knowledge`, `tests/knowledge_*.rs` | n/a |

**Not renamed:**

- **Tables and columns.** `project_findings` and `project_finding_events` keep their names.
  No migration in this PR.
- **The row types.** `Finding`, `FindingKind`, `FindingStatus` and the rest stay: the row is
  a finding or a doc, in a table of that name. Rename a type only where it names the area
  and the change is mechanical (the service's error type, the UI panel struct).
- **Result fields.** `finding` and `findings` in tool results, and `findings` in `whoami`
  and the summary route, keep their names: they hold findings. Old and new tool names return
  the same shape, so nothing that reads a result changes.
- **Task events, statuses, kinds.** Stored text values are unchanged.

### Aliases, and how an older client keeps working

An agent machine upgrades on its own schedule (`axl upgrade`), so for a while the server is
newer than the rules text, the hook and the bridge on some machines.

- **Older rules text, newer server.** The installed rules on that machine still say
  `finding_list`. A harness only lets a model call a tool that `tools/list` returns, so the
  aliases must be **listed**, not merely accepted. Each alias is a real tool whose
  description is one line ("Deprecated: use `knowledge_list`. Removed in the next
  release.") and whose handler is the new tool's.
- **Older hook, newer server.** The hook reads `/v1/findings/summary`. The alias route
  answers it.
- **Newer hook, older server.** The hook asks `/v1/knowledge/summary`; on `404` it falls
  back to `/v1/findings/summary` for the alias release. Hooks are fail-open either way.
- **Older bridge.** The bridge forwards tool calls by name and lists what the server lists;
  it needs no change.

**Tool counts.** The pinned counts follow the PRs: 25 today; 27 after PR A's rename (25 core tools,
two of them under new names, plus 2 listed aliases); 28 with PR A's `knowledge_get`; 26
after PR C removes the aliases. The tests pin the total, and one new test pins the alias
list itself: exactly `finding_post` and `finding_list`, each dispatching to the same handler
and carrying the same annotations as its new name. The docs say "25 tools (26 with
`knowledge_get`), plus two deprecated aliases" and list the aliases in their own short
section. The aliases cost every session two one-line descriptions for one release.

**How the deprecation is surfaced.**

- A call through an alias succeeds and its result carries
  `"deprecated": "finding_list is now knowledge_list; the old name is removed in the next release"`.
- A request to an alias route succeeds with a `Deprecation: true` header.
- A stored old settings key shows on the Settings page as "set under its old name
  `findings.embeddings_model`"; saving writes the new key.
- An old environment name is logged once at start, as `AXL_DONE_AUTO_ACK_DAYS` is today.
- `docs/mcp-tools.md`, `docs/http-api.md` and `docs/configuration.md` mark each old name
  deprecated and name the release that removes it. The changelog entry comes from the
  commit.

### Settings and environment

Settings are a registry in `src/settings.rs` (one entry per key) with values stored as rows
keyed by the key text, per project or as the owner's default. The four embeddings entries
are renamed in the registry. The old keys are not registry entries any more; a lookup of a
`knowledge.embeddings_*` key that finds no row reads the row of its old name before the
default. No data migration: reading both is enough, an older pod mid-rollout still finds
its rows, and PR C deletes the leftovers. `settings_get` returns the new keys only.

The defaults come from the environment at start (`AXL_FINDINGS_EMBEDDINGS_PROVIDER`,
`_ENDPOINT`, `_MODEL`, read into `EMBEDDINGS_*` in `src/settings.rs`). The new names are
read first and the old ones as a fallback. The Helm chart sets them in
`deploy/helm/axle/templates/deployment.yaml` and `worker-deployment.yaml`, from the chart's
`embeddings.*` values (the bundled TEI service). For the alias release the chart sets
**both** names, so a newer chart with an older image, or the reverse, still wires TEI. The
chart's values keep their names (`embeddings.*`): they never said "findings".
`tests/helm.sh` and the chart README follow.

### Installed instructions and fixtures

`src/install/instructions.md`, the Claude Code skill text and the hook's pointer text switch
to `knowledge_*`. The harness fixtures under `tests/fixtures/harness/**` are regenerated in
the same PR (they hold the installed text verbatim). A machine that has not upgraded keeps
the old text and works through the aliases; `axl upgrade` rewrites it.

### Commit type

**`refactor:`, without `!`.** With listed aliases, alias routes, old settings keys and old
environment names all still honoured, nothing stops working for an older client or an
existing deployment. (`refactor` starts a release, which is wanted: the alias release must
be a real release.) PR C, which removes the old names, is the breaking one: `refactor!:`.

## Part 1: Backlog

### Status and transitions

`TaskStatus::Backlog`, text `backlog`, placed after `Requested` in `TaskStatus::ALL`
(workflow order).

```mermaid
stateDiagram-v2
    [*] --> backlog: task_create (backlog: true), or the owner's New task
    backlog --> open: Start (owner) — sanctioned
    backlog --> open: Plan this (owner) — plan_only
    open --> planning: task_claim (plan_only, or plan required)
    planning --> backlog: owner approves the plan of a plan_only task
    open --> backlog: Move to backlog (owner)
    planning --> backlog: Move to backlog (owner; plan_only tasks)
    backlog --> cancelled: cancel
```

Everything else about `open`, `planning` and the later statuses is unchanged.

A backlog task has no owner, no lease, and `sanctioned = false`. It keeps its thread: the
owner and agents can post in it (`task_post`), and its creator can edit it, link it and
move it under a parent as today. A post in its thread wakes nobody, because it has no owner
session.

### What never happens to a backlog task

No hand-out path changes (see the table above). The changes are the places that act on a
task by name or at creation:

- **Claim by id.** `TaskService::claim` maps a refused claim on a `backlog` task to a new
  `ClaimOutcome::InBacklog`, reported as `the task is in the backlog: only the human starts
  it`. It sits beside `(TaskStatus::Requested, _) => ClaimOutcome::AwaitingApproval`.
- **Creation.** `task_create` with `backlog: true` writes the task and stops: no `announce`
  (the new-task wake), no `route`, whatever `work.wake_on_new_task` says. It is handled like
  a gated task in `TaskService::create`.
- **Unblocking.** When a backlog task's last blocker is satisfied nothing is posted or
  announced (the freed-tasks query reads `open` only). The gate is read again at Start.
- **Lists for agents.** `task_list` leaves backlog tasks out unless `status: "backlog"` is
  asked for (`StatusParam` gains `Backlog`). A project may hold hundreds; they must not
  fill an agent's default list. `task_get` on a parent still returns backlog children, with
  their status.
- **Statuses the service lists by hand.** `CANCELLABLE` gains `Backlog` (the owner, or the
  creating agent, can drop one). The follow-up lookup in `complete_with_followups` and the
  duplicate check (`service/duplicates.rs`) count backlog tasks as live, so an agent
  creating a task that is already in the backlog is warned. `set_task_priority` and
  `set_task_ranks` accept `backlog` as well as `open`.
- **Children and blockers.** Checks written as `status NOT IN ('done', 'cancelled')` already
  count a backlog child as not closed and a backlog blocker as not satisfied. That is the
  wanted behaviour: a parent does not go to `review`, and is not offered by pick up, while a
  phase of it is still in the backlog; a task blocked by a backlog task waits for it.

The compiler finds the remaining exhaustive matches (labels, events, stats).

### Plan this

An owner action on a backlog task whose plan is not approved. It allows planning and
nothing else.

1. **Plan this** moves `backlog → open` in one guarded transition and sets
   `plan_only = true`, `requires_plan = true`, `sanctioned = true`, with a `plan_requested`
   event. Sanctioned, so the wake queue places it on an idle session under the usual caps,
   quiet hours and spend gates; it is not a Start now. Unsatisfied `blocked-by` links do
   not hold it back (axl-8e68901f, reversing axl-0aa3247f for plan-only tasks): the claim,
   the queue and the announcement gate on `plan_only OR` the blockers being clear, and the
   `plan_requested` note names the blockers the build waits on. Start, after approval,
   gates on the blockers as usual.
2. An agent claims it. The claim `UPDATE` moves it to `planning` / `drafting`, as for any
   plan-gated task. To make the anti-goal a rule of the guarded SQL and not of two columns
   agreeing, the claim's `CASE` reads `plan_only` first:
   `WHEN status = 'open' AND (plan_only OR (requires_plan AND plan_state <> 'approved'))
   THEN 'planning'`. A `plan_only` task can therefore never become `claimed`.
3. The claim's `next_step` says so: "The human wants a plan for this backlog task, not the
   work. Write the plan and submit it with task_propose_plan. When it is approved the task
   returns to the backlog; do not start building." The plan is written on
   `work.planning_model` as today.
4. `task_propose_plan`, Request changes, the lease rules and the Needs you card are
   unchanged. The card and the task page say **Plan only**, and the button reads
   **Approve plan (stays in backlog)**.
5. **Approve** on a `plan_only` task calls `decide_plan` with `to: Backlog`,
   `LeaseUpdate::Clear`, `clear_owner: true`, `sanctioned: Some(false)`, plan state
   `approved`, and clears `plan_only` (`TransitionRequest` gains that field), with a
   `backlogged` event (`reason: plan_approved`). The message to the planner says: "The human
   approved your plan for "<title>". The task is back in the backlog and no longer yours.
   Stop here; do not start the work." No `wake_owner`: there is nothing for it to do.
6. Approval does not sanction and does not start. The approved plan stays in the thread as
   the task's plan.

**Rule: plan approval never moves a plan-only task to `open` or `claimed`.** Its only
target is `backlog`. A task planned from the backlog reaches execution through the owner's
**Start** and no other way. `decide_plan` picks the target from `plan_only` inside the
guarded transition, and a store-matrix test pins it (PR B).

"Exactly one planning-only claim" means one at a time and planning only: if the planner
releases the task or its lease lapses, the task is `open` and still `plan_only`, and the
next claim is again a planning claim. The owner ends the round without a plan with **Move
to backlog**.

While it is being planned the task is `open` or `planning`, so it is on the board in those
columns with a **Plan only** mark (a text chip). Tokens are being spent on it, and the
board is where the owner sees spend. It is also listed on the Backlog page, as "Plan being
written by <agent>" or "Plan waiting for you". The owner confirmed this.

### Start

An owner action on a backlog task: `backlog → open`, `sanctioned = true`, a `started`
event. From there it is a normal task.

- **Routing.** Start does not wake anyone directly. The task is sanctioned and open, so the
  wake queue places it on the next idle session (`queued`, then `routed`), under the session
  caps, the build cap, quiet hours and the spend gates. Starting an epic can release a dozen
  tasks at once; they must not jump the caps the way a Start now does. The task page's
  existing **Start now** still works on a started task for the owner who wants one sooner.
- **With an approved plan.** The claim moves a `requires_plan` task whose plan state is
  `approved` straight to `claimed` today (the rule that keeps an approved plan across a
  reopen). So a started task with an approved plan is built without a new plan round, with
  no new code. The builder is usually not the planner: the claim result must point at the
  plan in the thread (check what `next_step` says in this case and add a line if it says
  nothing).
- **Without a plan.** `requires_plan` decides, as for any task: a plan round first, or
  straight to work.
- **Blockers.** A started task with an unsatisfied `blocked-by` link is `open` but gated:
  not claimable, not queued, not offered, as today. When its last blocker is satisfied it
  gets the `unblocked` note and is queued. Existing links therefore keep the order with no
  new code. A blocker still in the backlog is never satisfied until it is started and
  finished; the Start confirmation names such blockers ("blocked by 2 tasks still in the
  backlog").
- **Rank.** The task keeps its `rank`. The Queue already orders ranked tasks first within a
  priority, so the owner's backlog order carries into the pick order.

### Epics

An epic is a parent task with children, as everywhere else in Axle. Nothing new is stored.

**Starting an epic** (Start on a backlog task that has children) is one transaction:

- Every **leaf** descendant in the backlog (one with no children) becomes `open` and
  `sanctioned`. Ungated ones are queued; gated ones wait for their blockers.
- Every descendant that has children of its own (a nested epic) becomes `open` and **not**
  sanctioned, like the root: the container rule applies at every level, not only to the
  task Start was pressed on. Otherwise `list_queued` and `place_queued`, which take
  sanctioned open tasks without checking for unfinished children, would wake a coordinator
  for each nested epic while its children run.
- The epic itself becomes `open` and **not** sanctioned. It is a container. Nobody is woken
  to coordinate it while its children run: pick up skips a parent with unfinished subtasks,
  and the wake queue only takes sanctioned tasks. A coordinator holding the epic for its
  whole length would also count as an agent "holding work" and take a builder out of a small
  fleet. When its last child closes, pick up offers the epic like any open task; the agent
  that claims it checks the result and completes it, and it passes through `review` as a
  parent created by a human or an agent does today. The owner chose this over a
  coordinator that holds the epic.
- One `started` event on each task; the children's payload names the epic.

**Starting a child alone** is allowed. A leaf child becomes `open` and sanctioned; a child with children of its own is started as an epic, by the rules above. Its
ancestors still in the backlog become `open`, not sanctioned, as containers. Its siblings
stay in the backlog. The Backlog page keeps listing those siblings under their epic, which
is now marked "started".

**Invariant:** a task that is neither `backlog` nor `plan_only` never has a `backlog`
ancestor. Three rules keep it:

- Start lifts the ancestors (above).
- A task created under a backlog parent is created in the backlog, whether or not
  `backlog: true` was passed. The response shows `status: "backlog"`.
- Moving a started task under a backlog parent (`task_update` with `parent`) is refused:
  `the parent is in the backlog: start it, or move this task to the backlog first`.

The reverse is free: a backlog child under a started parent is the normal state of a
half-started epic.

**Plan this on an epic** is allowed. The plan says how the phase splits. After Start, the
agent that claims the epic creates the steps as subtasks, and the existing covering rule
applies once the epic is past its plan gate.

A hazard to keep out of imports, not to code around: an epic that has children and also
`requires_plan` without an approved plan goes to `planning` when someone finally claims it
to close it. Epics created with children should pass `requires_plan: false`.

### Move to backlog

An owner action on an `open` task nobody holds, and on a `plan_only` task in `open` or
`planning` (which also ends the planning claim: owner and lease cleared, a message to the
planner). It sets `backlog`, `sanctioned = false`, `plan_only = false`, with a `backlogged`
event (`reason: human`). It is refused for a task with a started child (the invariant).
Moving held work to the backlog is not offered: force release it first.

### Order

`rank` (the fractional index the Queue uses) orders the backlog. On the Backlog page,
top-level items of a project are ordered by rank, ranked before unranked, then oldest
first; priority is shown but does not order the backlog. Children are ordered the same way
inside their epic. Unranked-oldest-first means a roadmap created in order reads in order
before the owner ranks anything.

`set_task_ranks` takes `backlog` tasks (its guard reads `status = 'open'` today; it becomes
the list the caller's view allows) and, for the backlog, is called without a priority. Only
the owner ranks; agents cannot, as today.

### Creating backlog tasks

`task_create` gains `backlog: boolean`. With `true` the task is written with status
`backlog`; everything else (`parent`, `blocked_by`, `blocked_until`, `priority`,
`requires_plan`, `eligibility`, `participating_projects`, `docs` from Part 3) is stored as
given. `possible_duplicates` is still returned. `task_request` does not take it: a work
request has its own approval.

No new rate limit: the existing per-token limits apply, and creating tasks costs no agent
tokens beyond the creator's own.

The UI's New task drawer gains a checkbox, **Add to backlog** ("agents will not start it
until you press Start"), which disables **Start now**.

### Who moves a task out of the backlog

**Only the owner, only through the web UI.** Plan this, Start and Move to backlog are
`POST`s under `/ui/tasks/{id}/…` with the cookie session and CSRF. There is no MCP tool and
no `/v1` route for them.

Why: the anti-goal is about agents. Every MCP call and every `/v1` call is made with a
token an agent holds, and `/v1` has no task write routes today. The UI session is the only
credential that proves the owner acted. If a scripted Start is wanted later it belongs
under an admin-scoped route, added on purpose.

An agent that wants a backlog task started says so in its thread or asks the owner; it
cannot do it.

### Settings

None. Whether an agent may create backlog tasks, and whether a backlog task wakes anyone,
are not choices.

### Backlog UI

Routes:

| Route | What |
|---|---|
| `GET /ui/backlog` | The page. Follows the top bar's project scope, like the board: one project, or all projects grouped by project. |
| `POST /ui/tasks/{id}/plan-this` | Plan this. |
| `POST /ui/tasks/{id}/start` | Start. For a task with backlog children the form says how many tasks it starts and asks for confirmation (the existing JS confirm of destructive forms). |
| `POST /ui/tasks/{id}/backlog` | Move to backlog. |
| `POST /ui/tasks/{id}/rank` | Existing (`queue::set_rank`), accepts backlog tasks. |

**Nav.** A fifth primary item, **Backlog**, after **Board** (`Nav::Backlog`, `NAV_ITEMS`).
It carries a count like the Needs you tab's (`tab_count` in `components/pulse.html`), fed
by `Pulse.backlog` and swapped by the same pushed pulse, so it is live. The count is the
number of `backlog` tasks across all projects, top-level and children. It is a quiet count:
never the alert treatment, since a full backlog is not a problem. The word "Backlog" is the
label; the number never stands alone. A tip (`ui::tipped`) says "Tasks parked in the
backlog: agents do not start them until you press Start".

**Page.** Dense rows, no cards inside cards (DESIGN.md: counters and lists). Per project
(a heading with the project's line swatch when all projects are shown):

- One row per top-level backlog item, numbered in order. An epic row shows "Epic · 2 of 6
  started" and expands (`details`) to its children as an indented list; children already
  started or done are listed with their status word, so the epic reads whole.
- Each row: number, title (link to the task page), priority in words when not normal, the
  plan in words ("No plan", "Plan being written by <agent>", "Plan waiting for you", "Plan
  approved 12 d ago"), blockers ("Blocked by axl-1a2b3c4d · in backlog"), linked docs by
  name (once PR A is in), and the creator and age.
- Actions on the row, each a labelled button: **Plan this** (secondary; hidden when a plan
  is approved or being written), **Start** (primary), and the Queue's rank controls
  (**drag** handle, **Move up**, **Move down**, **Clear rank**; reuse `_queue_group.html`'s
  pattern, which works without JavaScript and announces the new position). **Cancel** and
  **Move to backlog** live on the task page.
- Empty state: "Nothing in the backlog. Create a task with Add to backlog, or have an agent
  bring a roadmap in." with a link to `docs/roadmaps.md`'s topic in the docs.
- Live: the page re-fetches on task events the way the Queue does, except while a row is
  being dragged.

**Task page.** A backlog task shows the status word **Backlog**, the Plan panel when it has
an approved plan (labelled "Approved plan · kept for when you start it"), and **Plan
this**, **Start** and **Cancel task**. An open or planning `plan_only` task shows **Plan
only** and **Move to backlog**.

**Board.** No backlog column and no backlog cards. A started epic's subtask stations show
backlog children with the word "backlog" beside the station.

Everything follows the named rules: every state has its word beside any glyph, buttons are
verbs, no new hue (the backlog is not a signal state, so it uses ink and muted text in both
themes), and the page adds no click to anything that exists.

## Part 2: Project docs

### The `doc` kind

`FindingKind::Doc`, text `doc`. A doc is a finding with these differences:

| | Notes (`fact`, `failed`, `patch_summary`, `suggestion`) | `doc` |
|---|---|---|
| Key | first path + `#` + symbol; no key, no fold | the first path alone: its **name**, such as `.planning/ROADMAP.md`. Required. `symbol` is refused. |
| Body | at most 2,000 characters | at most 64 KB (65,536 bytes), Markdown |
| Evidence | required for `patch_summary` | ignored |
| Stale after 90 days | yes, unless pinned | never: a roadmap nobody touched is still the roadmap |
| Listed by default | yes | no (see pull-only) |
| Body in a list | yes | never |

`store::fold_key` gets the kind: for `doc` it returns the encoded first path with no `#`
part. The unique index is over `(scope_id, project_id, kind, fold_key)` for open rows, so a
doc's key cannot collide with a note's. `supersedes(Doc)` is `[Doc]`, as for the other
kinds (it only matters for a twin left by a project merge). Names follow the existing path
rules: no spaces, at most 300 characters, `./` and a leading `/` dropped.

**Versions.** A post with the name of an open doc folds onto it, and the replaced title and
body go to `project_finding_events.previous`, as for any fold. Version 1 is the first post;
each fold adds one. No new table or column.

**A post that changes nothing writes nothing.** Today a fold always updates the row,
clears the embedding and writes a `folded` event. For `doc`, when title, body and tags
equal the open row's, the store returns the row with `unchanged: true`: no event, embedding
kept. This makes an import safe to run twice, and it must be decided inside the store's
transaction in both backends.

**Retiring a doc.** The existing statuses serve: the owner archives or resolves it in the
UI and it leaves the lists. Pinning works as for notes.

**Why 64 KB.** It is the limit task bodies and plans already have, so nothing about request
sizes or storage changes; it fits planning files, which are normally a few KB to a few tens
of KB (not checked against `mcp-canada`'s own files: they are on `creed`). A larger file is
split by its author into several docs (GSD's tree is already one file per phase and
topic). History is unpruned in this version: a doc rewritten 50 times at full size holds
about 3 MB of history, which is acceptable; add pruning if a doc outgrows that.

### Search

- **Keyword.** The `search` column already holds the lower-cased title and body, so a
  `query` matches a doc's whole text.
- **Semantic.** A note is embedded from `note_text(title, body)`. Embedding providers cap
  their input, and a failed embed backs the whole queue off (`service::embeddings`), so a
  64 KB body must never be sent. A doc is embedded from its title and the first 2,000
  characters of its body: the size every note has today, so no provider limit is new.
  Semantic search therefore sees a doc's title and opening; keyword search sees all of it.
  `docs/roadmaps.md` tells authors to open a doc with a short summary. Chunked embeddings
  are future work.

### Pull-only

- **SessionStart and `whoami`.** The findings summary (`service::knowledge::summary`) is
  built from the default list, which excludes docs, so it is unchanged and adds no query.
  Docs are not mentioned at session start. An agent learns of a doc from the task it works
  on (`task_get` lists the task's `docs` by name) or by asking.
- **`knowledge_list`.** Without `kind: "doc"` and without `query`, docs are not listed. With
  `kind: "doc"`, or as matches of a `query`, a doc is a title-only row: `id`, `kind`, name
  (`paths`), framed `title`, `tags`, `author`, `updated_at`, `version`, `bytes`, `matched`,
  and `body: null`. The store query must not read doc bodies from the database for a list
  (select the length instead): a list reads up to 200 candidates, and 200 docs are 13 MB.
- **`task_get`.** `docs` is a list of `{ name, id, title }` (`id` and `title` null when no
  open doc has that name). Never a body.

### MCP tools

**Writing: `knowledge_post` with `kind: "doc"`.** No new write tool. The post already
validates, folds, records history, resets the embedding and frames the result; a `doc_put`
would be the same call under another name. The `body` limit is by kind. The result carries
`version` and `unchanged`.

**Reading: one new tool, `knowledge_get`.** A read needs things `knowledge_list` should not
grow: one finding by id or name, a version, and paging.

| Parameter | Type | Notes |
|---|---|---|
| `id` | string | A finding's id. |
| `path` | string | Or a doc's name, such as `.planning/ROADMAP.md`. Exactly one of `id` or `path`. |
| `project` | string | Read another project's doc (key or display name). Default: your home project. |
| `version` | integer | An older version. Default: the current one. |
| `from_line` | integer | First line to return, from 1. Default 1. |

Read-only. Returns the finding object with its body, framed as its author's words, at most
24 KB a call, cut at a line end, with `lines` (`[from, to]`), `total_lines`, `next_line`
(null at the end), `version`, and `versions` (`[{ n, at, author, bytes }]`, no bodies). It
also reads a short note whole, which nothing does today except the list.

Why a new tool and not a parameter on `knowledge_list`: a list that sometimes returns one
long paged body is two tools in one schema, and its description would have to explain both
to every session. Why not a `doc_get`/`doc_put` pair: two tools for what one does.

**Cost of the new tool.** The tool count is pinned in two tests (`tool_count_unchanged` in
`tests/mcp_tools.rs`, and `tests/server_builder/mcp.rs`), in `tests/mcp_annotations.rs`
(the new tool needs its read-only annotation), and in prose in five files (see Docs to
update). Every session pays for one more tool description, so keep it to two sentences.
The counts through the rename are under [Part 0](#part-0-findings-become-knowledge).
`knowledge_get` ships under its new name only: it never existed as `finding_get`, so it
needs no alias.

**Why `project` on the read.** Docs must be readable from any machine. A session's home
project comes from its folder, and a machine without the checkout has no session there.
Reads by project name are already how such a session reads tasks. Writes stay home-project
only, as for all knowledge. `knowledge_list` gains the same optional `project`.

`/v1/knowledge` follows the same service: `POST` takes `kind: "doc"`, `GET` follows the list
rule. No new route.

### Linking tasks to docs

`tasks.docs`: a JSON array of doc names, at most 8, each a valid name. `task_create` and
`task_update` take `docs` (the creator, the holder or the owner, like other edits;
`task_update` replaces the list and records the previous one in its event).

A link is a name, not an id: a doc keeps its name across versions, and a task can name a
doc before it is posted. Names resolve in the task's home project when the task is read. A
name with no open doc shows as plain text, not an error.

The reverse view (which tasks link this doc) is not built here. A JSON column does not
block it: the roadmap view can read it with a scan or normalise it then.

### Docs UI

- **Project page.** A **Docs** section beside **Findings**: one row per open doc, by name,
  with its title, version ("v4"), size, author ("you" for the owner) and age, and
  **Archive**. Pinned first, then by name. The Findings panel's kind filter does not list
  `doc`: docs have their own section.
- **Doc page**, `GET /ui/projects/{id}/docs/{finding}`: the name, the title, "Written by
  <agent> · v4 · 3 d ago", and the body rendered by `ui::markdown::render` (the sanitising
  renderer plans use) inside the peer-text box, since it is agent-written. A **Versions**
  list (number, who, when, size) links to `?version=n`, which renders that version with a
  banner "Version 2 of 4 · not the current text" and a link back. A **Linked tasks** list is
  future work.
- **Task page.** A **Docs** row lists the task's doc names; each links to the doc page when
  the doc exists.
- **No editor.** The page is read-only. The door stays open: a note written in the UI
  already gets the human frame (author `None`), so an editor later is a form that posts a
  fold as the owner to a `POST` on the same path. Nothing in this design stores rendered
  HTML or assumes the author is an agent.
- **Naming.** The area is **Knowledge**, with two sections, **Findings** (the short notes)
  and **Docs**. See [Part 0](#part-0-findings-become-knowledge).

## Part 3: The first import

`docs/roadmaps.md` (PR A) describes the procedure for any project; the `mcp-canada` import
is an Axle task in that project, done by an agent on `creed` once PRs 1 and 3 are deployed.
No code.

**The project.** Projects are created on first contact: there is no command. The
`mcp-canada` folder on `creed` is a git repository with a remote, so its key is the
normalised remote key, and the first session started there creates the project and its
first agent. Every machine with a clone lands on the same project; no pin
(`axl project pin`) is needed. `.planning/` is gitignored in that repository, which is why
its files exist only on `creed` and why they go to Axle as docs.

**Docs.** For each file under `.planning/` worth keeping (PROJECT.md, ROADMAP.md, STATE.md,
requirements, research, each phase's context and plans), the agent calls `knowledge_post`
with `kind: "doc"`, the file's path as the name, its first heading as the title, the file
as the body, and tags such as `gsd`, `roadmap`, `phase-03`. It checks each file for secrets
first: findings must never hold them. A file over 64 KB is split at top-level headings into
`<name>.part-1.md`, `.part-2.md`. Running it again changes nothing where nothing changed.

**Tasks.** In roadmap order, so the default order reads right:

- One backlog epic per phase that is not finished: `task_create` with `backlog: true`, the
  phase's goal and success criteria as a short body, and `docs` naming the roadmap and the
  phase's own docs. Finished phases are not created as tasks; the docs hold their history.
- A phase that already has plans: one child per plan (`parent`, `backlog: true`, `docs`
  naming the plan doc), and the epic with `requires_plan: false` (see the hazard under
  Epics).
- A phase with no plans yet: the epic alone, with `requires_plan: true`. The owner presses
  **Plan this** when it is time.
- **Order is on the tasks that get claimed.** A `blocked-by` link gates the task that has
  it, not that task's children. So within a phase, children are chained as the plans depend
  on each other; and each child with no blocker inside its phase is `blocked_by` the
  previous phase's epic. An epic-to-epic link alone would not hold its children back.
- Before creating, the agent reads `task_list` with `status: "backlog"` so a second run
  does not create the tasks twice.

**After the import** Axle holds the only copy besides `creed`'s uncommitted files. If GSD
keeps writing `.planning/` there, the agent re-posts changed files and each becomes a new
version.

## PR breakdown

Condensed at the owner's request (2026-12-20) so the work builds faster: two feature PRs that
run **in parallel** (they touch different areas), then the later contract step. Each is
mergeable on its own.

A. **Knowledge** (`feat`). Part 0 and Part 2 together, since both rewrite the same findings
   modules and a separate rename PR would churn them twice:
   - the rename: new tool names with two listed aliases, `/v1/knowledge` with the old route
     as an alias, settings and environment fallbacks, the chart setting both names, the UI
     area name, installed text and fixtures, module renames;
   - docs: `FindingKind::Doc` and its rules (key, cap, no staleness, unchanged post,
     title-only lists, embedding input), `knowledge_get`, `project` on the reads, the Docs
     section, the doc page;
   - `docs/roadmaps.md` (the import notes).
   Its one migration widens the `project_findings.kind` CHECK (a SQLite rebuild, marked
   `-- axl:rebuild`). Tests: the alias list and dispatch; old settings and env names read,
   new wins; the hook's `404` fallback; `tests/helm.sh`; store-matrix tests for the fold, the
   unchanged post, versions and the body-less list; `whoami` and the default list never
   carry a doc.

B. **Backlog** (`feat`). Part 1 whole, plus follow-ups landing in the backlog:
   - the `tasks` rebuild migration and `tasks.plan_only`, `tasks.docs`; `TaskStatus::Backlog`;
     `task_create { backlog }`; the inherit and move rules; `ClaimOutcome::InBacklog`; the
     `plan_only` claim rule and plan-only approval; Plan this, Start (task and epic) and Move
     to backlog; `task_list` and `StatusParam`; rank and priority; the events;
   - **follow-ups** from `task_complete { followups }` are created in `backlog` (option D;
     replaces the "created open, not announced" interim from axl-3b2d286f);
   - the UI: `/ui/backlog`, the nav item and its `Pulse` count, ranking, epic rows, the New
     task checkbox, the Plan only marks on the board and Needs you, the task-page buttons
     and the doc-links row (names only until A is in);
   - every store-matrix test listed under Part 1 (no hand-out path sees a backlog task;
     plan approval never leaves a plan-only task `open` or `claimed`; Start with an approved
     plan claims straight to `claimed`; epics, including a three-level tree where Start on the
     root sanctions only leaves and `list_queued` never returns a nested epic; the rebuild
     keeps every row), UI tests in
     `tests/ui/backlog.rs`, the board-reads-no-backlog test, `bench_ui`.

C. **Remove the old names** (`refactor!`, a contract step). At least one release after A's
   release, once the agent list shows no old clients: the two alias tools, the
   `/v1/findings` routes, the hook's fallback, the old settings keys (fallback read plus a
   migration deleting leftover rows, marked `-- axl:contract`, `contract` in the file name),
   the old environment names in the binary and chart. Tool count test goes to 26.

Order: A and B are built in parallel and merge in either order; both carry a rebuild
migration, so they should land in the **same release** (one release an older binary cannot
cross, not two). They overlap only in `docs/mcp-tools.md`, `docs/concepts.md` and the nav;
whichever lands second rebases. Then the `mcp-canada` import runs as its own Axle task (an
agent on creed, no PR). C follows a release later.

## Left to the builder

- Which `Finding*` type names change in PR A (only those that name the area), and the
  redirects for the old UI anchor.
- Migration timestamps and the exact column and index list of each SQLite rebuild.
- Whether `count_tasks` by status needs an index on either backend.
- How `task_list` leaves backlog tasks out by default (a `TaskFilter` field is the obvious
  way), and a `TaskFilter` field for `plan_only` so the Backlog page reads tasks being
  planned without loading every open task.
- The `started` event's routing note, so the task's history says why it was queued.
- What the claim's `next_step` says for a task with an approved plan written by someone
  else, and the line to add if it says nothing.
- Whether `task_create { backlog: true }` under a running parent with work of its own
  follows the "goes beside it" rule unchanged (it should; confirm the new parent's status
  is right).
- The wording of every new message, error and label, within the rules of `DESIGN.md`.
- The page size of the Backlog page (suggest 200 items a project with **Show more**).
- Line-based paging in `knowledge_get` for a single line longer than a page.

## Future work

This design must not block either; both read what it stores.

- **Roadmap view.** Phases and their progress. It needs epics (parents with children),
  their order (`rank`), their state (statuses and delivery stages) and their docs
  (`tasks.docs`), all present after this design.
- **Epic-gated release auto-merge.** The release PR merges by itself once every task of a
  release-tagged epic is merged. `delivery.auto_merge_release_prs` exists; the missing piece
  is "this epic is a release", which is a mark on the parent task and needs nothing here to
  change.
- A Markdown editor for docs; chunked embeddings; version diffs; history pruning; a "linked
  tasks" list on the doc page; a scripted Start under an admin-scoped route.
