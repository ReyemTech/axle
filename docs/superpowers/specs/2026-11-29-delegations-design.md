# Delegations: subagent dispatches, liveness and session heartbeats

Status: steps 1 (store, hook capture, liveness, lease renewal) and 2 (resume block, UI,
MCP) built. The implementation plan is
[`docs/superpowers/plans/2026-11-29-delegations.md`](../plans/2026-11-29-delegations.md). Axle task
`01a223c2` (plan approved 2026-11-28), step 1 is `axl-c206a12f`.

## Goal

Axle knows what every subagent of a session is doing without the agent reporting it, and
that record survives a compaction or restart that kills the subagents. A session working for
hours without calling an Axle tool keeps its leases.

## Plan (from the approved task)

0. Spike: what Claude Code's hook payloads carry for subagents.
1. **This step.** A `delegations` store area, capture in `axl hook`, liveness, and a
   heartbeat on every hook event that renews the session's leases.
2. The resume block lists each held task's delegations; the task page and the sessions page
   show them; MCP `delegation_list` / `delegation_get` (read-only, brief framed).
3. The stall check (`work.stall_minutes`, Needs you: re-dispatch, release, dismiss).

Not doing: storing transcripts, controlling subagents, timed status reports.

## What the hooks carry (step 0, from the docs)

- PreToolUse and PostToolUse fire inside subagents too and carry `agent_id`, `agent_type`.
- SubagentStart carries `agent_id`, `agent_type`; SubagentStop `agent_id`,
  `agent_transcript_path`, `last_assistant_message`.
- The Agent tool's `tool_input` has `prompt`, `description`, `subagent_type`, `model`,
  `isolation`; its `tool_response` has `status` (`completed` or `async_launched`),
  `agentId`, and `outputFile` for a background subagent. PostToolUse fires at launch for a
  background subagent and at the end for a foreground one.

Still unconfirmed (no live session was run for this step): whether background subagents
survive a compaction, whether `session_id` is stable across one, whether SubagentStop fires
for a background subagent, and whether the response names a worktree. The design does not
depend on any of them (see the rulings).

## Data

`delegations` (both dialects, migration `202611290304_delegations`): id, session, agent,
project, optional task, `call_id` (the harness's `tool_use_id`, unique per session),
`harness_agent_id`, description, brief (at most 64 KB), model, subagent_type, isolation,
output_path, status (`active|done|lost`), created_at, last_activity_at, last_tool,
finished_at. `quiet` is not stored: an `active` row read 5 minutes or more after its last
activity is `quiet` (`store::QUIET_AFTER`, fixed until step 3).

Store methods (one contiguous block in the trait): `record_delegation`,
`delegation_activity`, `mark_delegations_lost`, `list_delegations` (by task or session; what
step 2 reads).

## Flow

The hook sends `POST /v1/activity` for every event but SessionEnd and Notification,
alongside the event's own requests, inside the same budget, every error dropped. The handler:

1. `touch_tool_call` and `renew_by_heartbeat`: the existing MCP-call path, so a hook event
   counts exactly like a tool call. This is the fix for the silent lease expiry: the bridge
   heartbeat stops renewing after the 2-hour idle cap, and a session working with Bash and
   Edit never reset it.
2. SessionStart with source `compact` or `resume`: the session's `active` delegations become
   `lost`.
3. PreToolUse on `Agent`/`Task`: insert the dispatch, linking a task.
4. PostToolUse on `Agent`/`Task`: the launch, on the row with the same `call_id` (inserted
   if PreToolUse was lost). `completed` marks it done.
5. Any event with `agent_id`: bump that subagent's delegation (SubagentStop: done).

## Rulings

- **PreToolUse is registered with matcher `Agent|Task` only.** Every other tool call already
  runs PostToolUse; a second hook process on each would double the hook cost for nothing.
  Subagent liveness comes from their PostToolUse events.
- **The heartbeat touches `last_tool_call_at`**, not a new column, so the existing idle cap
  and renewal rules apply unchanged; no session `last_tool` is stored (the delegation keeps
  its own). Notification (idle) and SessionEnd are not activity: an idle session must still
  stop renewing after the cap.
- **Pairing.** PreToolUse and PostToolUse pair by `tool_use_id`. A foreground subagent's
  PostToolUse comes only when it ends, so its id would be unknown while it runs: SubagentStart
  (and, failing that, the first event of an unknown `agent_id`) attaches the id to the
  session's oldest open dispatch of the same `subagent_type` (`general-purpose` when none was
  named) that has no subagent id. The later PostToolUse sets the authoritative `agentId`.
  A launch report that names an `agentId` first takes the row already carrying it (whatever
  its status: a foreground subagent may have stopped before its PostToolUse), so it never
  inserts a second delegation for a known subagent; only without a match does it fall back to
  the newest open dispatch with the same description (no `tool_use_id`). With a
  `tool_use_id`, the call's row wins and takes the subagent id from any row SubagentStart
  guessed wrong, with that subagent's done state: the guessed row goes back to `active`
  (no `finished_at`, its own call id kept) and the call's row becomes done at the time the
  subagent stopped.
- **One subagent id, one delegation.** A unique index on `(session_id, harness_agent_id)`
  (where set) makes a double attach impossible. Writes that set a subagent id are serialised
  per session: SQLite by its write lock, Postgres by a transaction advisory lock keyed on the
  session (two-key form, taken after MERGE_LOCK and before TASK_LOCK). An attach that still
  meets the index is a plain activity bump of the row that has the id, never an error.
- **Task link.** Full UUIDs and `axl-` short ids are read from the brief in order (at most
  10). The first one whose task the session's agent owns (resolved through `merged_into`)
  and that is not `done` or `cancelled` wins. Otherwise the session's only `claimed` **or
  `planning`** task (a subagent researching a plan belongs to it), if there is exactly one.
  The link is decided once, at insert.
- **Lost is eager, revived by activity.** At SessionStart(compact/resume) nothing has acted
  since that start, so the open rows are marked `lost` at once; the next event from their
  subagent sets them `active` again. That is "no activity since that start" without a
  read-time comparison. It is scoped to the Axle session: a resume that gets a new bridge
  (new Axle session) leaves the old session's rows `active`, reading as `quiet`; the stall
  check in step 3 covers those. `clear` does not mark anything lost.
- **Locks.** Postgres: `record_delegation` runs in `begin()` (MERGE_LOCK shared), resolves
  the agent and project, then takes TASK_LOCK before reading tasks for the link. Activity
  and lost-marking are single statements that store no project, agent or task id, so they
  take neither lock (like `touch_tool_call`). SQLite: `BEGIN IMMEDIATE` where a read
  precedes the write.
- **Merges.** Delegations are live state: a project merge moves `project_id`, and a folded
  agent's rows move to the survivor (`merge_project`, both backends).
- **Worktree.** Not confirmed to be in the response; the hook forwards `worktreePath` if it
  is ever there, else the background `outputFile` is the stored path.
- **Brief** is cut to 64 KB at a character boundary in the hook and again on the server. It
  is peer text: step 2 frames it wherever an agent sees it.

## Tests

- `tests/store_delegations.rs` (`store_matrix!`, both backends): task linking, launch
  pairing, attach/bump/finish, quiet at read time, lost and revival, merge following.
- `tests/http_v1.rs`: `/v1/activity` keeps leases past the idle cap (the bridge heartbeat
  alone lets them lapse), records the full sequence, caps the brief, 403 for another token.
- `tests/hook.rs`: the real binary through a dispatch, launch, subagent tool call,
  compaction and SubagentStop, printing nothing; the new hooks fail open.
- `tests/install_claude_code.rs` and its goldens: the three new hook registrations.

## Step 2: where delegations show

- **Resume block.** `POST /v1/resume` adds `delegations` (at most 5 per held task) and
  `delegations_total`. Order: `lost`, `quiet`, `active`, then `done`, newest first within each,
  so what needs attention is never cut. The hook prints one line per delegation (status, type,
  last tool; description and output path framed as the dispatcher's words) and, under a `lost`
  one, `re-dispatch with the saved brief: delegation_get <id>`. The hook now sends
  SessionStart's `source` to `/v1/resume`, which marks the session's open delegations `lost`
  before listing them: the activity report does the same but runs concurrently, so without this
  the block could show them `active`.
- **No branch or last commit.** The server never learns a subagent's branch (the response
  carries no worktree, per step 0), and asking git on the agent machine for each delegation
  would cost hook time. Left out; the output path is shown instead.
- **Task page.** A Delegations section, newest first, each with a chip whose text is the
  status; the chip's outline only echoes it (active: ok outline, quiet: warn, lost: danger,
  done: muted). Description and output path are marked as peer text and escaped.
- **Overview (machines and sessions).** Each agent row gains one line under its task:
  `last activity <ago> · <tool>`, from its latest session's `last_tool_call_at` (MCP calls and
  hook events) and a new `session_tools` table (one row per session, the last tool its hooks
  reported, replaced only by a newer report). A table of its own rather than a `sessions`
  column, so the hot `sessions` row mapping stays untouched.
- **MCP.** `delegation_list` (filters `task`, `session`; neither means the caller's own agent;
  newest first, `limit` 20, at most 100) and `delegation_get` (adds the brief). Like
  `task_get`, any agent may read any delegation: Axle's tasks and threads are readable across
  projects, and the brief is framed as the dispatcher's words. Labels the agent chose (type,
  model, isolation, tool, harness id) have frame markers defused.
- **Store.** `DelegationQuery` gains `agent` and `newest`; new `get_delegation`,
  `record_session_tool`, `session_tools`.
