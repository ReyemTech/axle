# Resume after compaction

Status: approved by the owner (Axle task `01a222f2-ba0d-7124-9ab0-30066aaaf650`, option A plus
lease renewal on resume and plan quick replies), built on `feat/resume-after-compaction`.

## Problem

After a compaction, `/clear` or a resume, an agent knows which tasks it holds (the
SessionStart status line) but not where each task's work lives (checkout, worktree, branch),
what it last did, or that a lease silently expired during the compaction. Subagent worktrees
are recorded nowhere. Separately, a plan that asks "A, B or C?" could only be answered with
**Request changes**, so picking "A" kept the task in planning.

## Design

### Workspace on every task

- **Storage.** Migration `0013_task_workspace` (the number may shift when other open PRs
  land) adds `task_workspaces`: one row per task with `host`, `path`, `branch`, `explicit`,
  `pin_session` and `updated_at`, in both stores. A separate table keeps `tasks` (which
  SQLite rebuilds when a CHECK changes) untouched. Every change also appends a `workspace`
  task event whose payload holds the new value, the previous one and the source (`auto` or
  `explicit`), so history stays append-only.
- **Automatic capture.** The bridge detects the session's folder, git worktree root and
  branch (`git rev-parse --show-toplevel --abbrev-ref HEAD`, 1 s timeout, fail-open) before
  `task_claim`, `task_post` and `task_complete`, and sends them as `X-Axl-Cwd`,
  `X-Axl-Worktree` and `X-Axl-Branch` (percent-encoded). Headers are fixed per MCP connection,
  so the bridge reconnects when the workspace differs from the one its connection carries;
  the Axle session is unchanged (`X-Axl-Session`). The server records the worktree root (else
  the folder) and branch, with the agent's host, on every task the session holds: after the
  claim, before the post and the completion (a done task is no longer held). A failure is
  logged and never fails the tool call.
- **Explicit override.** `task_update` takes `workspace: {path, branch}` (creator or holder,
  task not closed). It is pinned to the task's owner session at that moment: automatic
  capture from a different path leaves it alone while the owner is unchanged; capture from
  the same path still updates the branch. After a new owner claims the task, automatic
  capture applies again.
- **Rule placement.** The decision (`workspace_change`) is one function shared by both stores,
  applied inside the write transaction to rows read under lock. Postgres takes `MERGE_LOCK`
  shared (`begin`), then `TASK_LOCK` for the multi-row capture, then the task rows `FOR
  UPDATE`; the explicit write locks one task row. The caller's agent is resolved through
  `agents.merged_into` inside the transaction (`live_agent`, and `insert_event` for the
  event's actor), so a workspace written through a folded agent lands as the survivor's.
  The workspace sits on the task, so it follows the task through a fold. Time comes from Rust.
- **Instructions.** The harness rules gain: when work for a task moves to another worktree or
  directory, set the task's workspace with `task_update`.

### Resume block at SessionStart

- The hook now reads its stdin (at most 500 ms, so the rules are always printed) for `source`
  and `cwd`. On `startup` nothing changes.
- On `compact`, `resume` or `clear` it calls `POST /v1/resume` with the detected workspace.
  The server records it, renews the session's leases and returns up to 10 held tasks with
  title, status, workspace, last post (newest thread message of kind `message`, not the
  task's own first message) and lease outcome. The hook prints one framed entry per task and
  ends with "Continue these; fetch_inbox for new mail." A server without `/v1/resume` gets
  the old status line. Everything runs inside the existing 2.5 s network budget.
- **Lease renewal.** Heartbeat renewal deliberately skips expired leases (and the idle cap
  stops it while a session makes no tool calls, as during a long compaction), which is how
  three tasks silently lost their leases. Rather than change heartbeat semantics, resume
  renews explicitly: live leases are extended like a heartbeat (ignoring the idle cap), and
  each expired one goes through the ordinary guarded `renew`, whose `WHERE` requires
  `owner_session_id` to still be this session. A task another agent claimed since has a
  different owner, so it is never taken back; it is reported `expired` with a hint to
  `task_renew` or `task_release` it. A submitted plan (no lease runs) is `waiting`;
  `blocked` and `review` hold no lease.
- **Not here.** The PR number, unresolved review threads and CI state come from delivery
  data, which is not on this branch (#26); the entry omits them until it is.
- `claude --resume` starts a new bridge and so a new Axle session, which holds nothing yet:
  the block lists only what this session holds.

### PreCompact hook (Claude Code)

`axl hook pre-compact` posts the detected workspace to `POST /v1/workspace` and prints
nothing; any failure is one stderr line and exit 0, so it never blocks compaction.
`axl install` registers it (timeout 5 s) with the same backups and manifest as the other
hooks.

### UI

The task page's Lease panel shows a **Workspace** line (`host:path`, branch, how it was
recorded, when). Display only; the path and branch are shown as agent-reported text.

### Plan quick replies

`task_propose_plan` parses lettered options from the plan text (`A)`, `A.`, `A:`, `A —`,
`**A** —`, `(A)`; consecutive from `A`; the last run of 2 to 4) and stores them in the plan
message's existing `options` column (migration 0005, the message quick replies). The Needs-you
plan card and the task page show them as **Approve with:** buttons plus an optional note.
Picking one calls `approve_plan_with`, which approves the plan and records the choice (and
note) as the `plan_approved` event's note and in the go-ahead message ("Their choice: …").
Free text under **Request changes** still requests changes.

## Not in scope

- Moving the agent (`cd`) or running anything automatically: the block is information.
- Storing the conversation.
- Codex's PreCompact: only Claude Code's hook is wired.
