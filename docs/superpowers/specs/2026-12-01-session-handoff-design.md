# Session handoff: Axle resets a full session and the next one continues — design

Status: approved by the owner (2026-12-01), task `axl-48d509df`. Decisions marked *Controller's
call* were made for the builder; the ones only the owner can make are in "Open questions".
Builds on the wake-up design (`2026-11-28-wake-up-design.md`), resume after compaction
(`2026-11-28-resume-after-compaction-design.md`), settings (`2026-11-28-settings-design.md`),
delegations (`2026-11-29-delegations-design.md`), harness adapters
(`2026-11-30-harness-adapters-design.md`) and the autonomy draft
(`2026-12-01-autonomy-design.md`, not merged). Line numbers are at `origin/main` `d378531`
(PR #91, "codex bind probe"); local `main` is behind it.

## Why

Today the owner runs the `/session-handoff` skill by hand (`~/.claude/skills/session-handoff/`):
the agent writes `.claude/handoff-pending.md` in a fixed structure, the human types `/clear`,
and a SessionStart hook injects the file into the fresh session. It works, but the human has
to notice that the context is filling, ask for the handoff, type `/clear`, and then type
"continue". Axle sees the context fill, the turn state and the subagents of every session, so
it can run that loop itself.

Success: an agent working a long task in a herdr pane reaches 70% context, finishes its turn,
writes a handoff when Axle asks, and is cleared and continued in place. The human sees one
history line ("Handed off at 72% context; continued in a fresh session") and types nothing.
Outside herdr the human types `/clear` and nothing else.

## Goals, non-goals and anti-goals

**Goals**

1. **Three triggers** (owner decision): the context is filling (`handoff.context_percent`,
   70% by default); a task finished, before the next one (pairs with autonomy's chain mode);
   the **Hand off** button in the web UI. Never "the agent decides on its own".
2. **Before auto-compaction.** The handoff fires below the harness's compaction threshold.
   Auto-compaction stays on as the fallback, since not every session runs through Axle; when
   it wins the race, the handoff is cancelled and today's resume block takes over.
3. **Reset without the human:** **A**, clear in place where a terminal driver allows it
   (herdr verified; tmux opt-in and unverified). Otherwise **C**: Axle tells the human
   "Handoff ready — type /clear", and Axle's SessionStart hook injects the handoff. Either
   way the human never types "continue from handoff".
4. **Never cut off running work.** The reset happens only at a safe point: the turn ended, no
   subagent or background task is running, no build is running in that session. Without a
   safe point Axle waits; auto-compaction remains the fallback.
5. **The handoff lives in Axle**, so it survives a lost injection or a machine change, shows
   in the UI, and can be read again.
6. **The fresh session inherits the old one's work**: claimed tasks, leases, pending wakes,
   open delegations and session-addressed mail move to it if its Axle session id changed.

**Non-goals (v1)**

- Codex in-place reset (`thread/compact/start` + `thread/inject_items`, not run) and
  OpenCode (`POST /api/session/:id/compact`, no route to its TUI). Both are later items; Codex
  gets compose, injection and C where its hooks allow (unverified).
- Using herdr or tmux as a general wake channel (typing wake prompts). Possible later; this
  design only types `/clear` and the continue prompt.
- Starting harness sessions, or handing off to another machine or harness.
- Editing the user's own `/session-handoff` skill or its hook. Both can stay installed (see
  "Coexistence").

**Anti-goals: failure even if it "works"**

- **Typing into the wrong pane.** The driver acts only after it re-verifies that the pane
  still holds this exact harness session; anything else falls back to C.
- **Killing work.** No reset with a turn running, a subagent open, a background shell or build
  the agent reported, a pending permission prompt or question, or a herdr pane not `idle`.
- **Agent-initiated resets without a reason.** `session_handoff save` without an open request
  from Axle is refused unless it names one: `reason: "user"` (the user asked in the session)
  or `reason: "context"` (gated by `handoff.enabled`, `handoff.on_context` and a 40% floor).
  Added by axl-c05b7e76; the row records it in `origin`.
- **Loops.** One handoff per session per trigger episode; the context trigger re-arms only
  in the new session; a compose that is not saved expires after one retry.
- **Losing the handoff.** Injection is at most once, but the body is kept and readable
  (`session_handoff read`, the UI) whatever happens to the injection.

## What exists (research)

| Piece | Where | What it gives the handoff |
|---|---|---|
| Axle session identity | `src/bridge/session_file.rs`, `src/bridge/mod.rs:463` | The Axle session is the **bridge process** (`SessionId::new()` at start), not the harness's chat id; OpenCode maps chat ids to sessions (`src/bridge/natives.rs`). Hooks find it via `~/.axl/sessions/<harness-pid>.json`. |
| SessionStart hook | `src/hook/mod.rs:863` `session_start`, `:232` `StartInput` | Injects the rules and, for `compact`/`resume`/`clear`, the resume block from `POST /v1/resume` (`src/http/v1.rs:900`). The handoff rides on this answer. |
| Stop hook | `src/hook/mod.rs:534`, `run_mail` `:1241` | Runs at turn end, may block once (`decision: block`, loop guard `stop_hook_active`), already reads the transcript for usage (`usage` `:832`). The compose prompt and the transcript context reading ride on it. |
| PreCompact hook | `src/hook/mod.rs:1135`, installed in `src/install/claude_code.rs:83` | Tells Axle a compaction is starting: cancels an unsaved handoff. |
| Turn state, wake caps, pending wakes | `src/service/wake/mod.rs` (`on_turn_report` `:919`, `fire_pending` `:627`) | Idle detection (`IDLE_SETTLE` 5 s), the wake path for the compose and continue prompts. |
| Per-session event stream | `Event::WakeRequested` (`src/events.rs:47`), filter `src/http/v1.rs:1121`, bridge listener `src/bridge/wake.rs:221` | How the server reaches a bridge on the agent's machine. The listener opens a stream only when a wake adapter is usable (`wake_round` `:265`); the reset needs it either way. |
| Delegations | `src/store/mod.rs:930-985`, `service::delegations::resumed` `:200` | Open subagents per session (safe point). `clear` does not mark them lost, which matches the spike (background subagents survive `/clear`). |
| Session-keyed rows | `tasks.owner_session_id`, `task_workspaces.pin_session`, `delegations.session_id`, `pending_wakes.session_id`, `message_recipients.recipient_session_id`, `sessions.wake_task_id` | What re-keying moves. |
| Settings | `src/settings.rs:185` (`KEYS: [KeySpec; 16]`) | Per-project keys with `enforced` staging. |
| Statusline wrapper | Autonomy PR 2 (`axl statusline`, `<pid>.limits`), not merged | The same wrapper can write `context_window` to `<pid>.context`. |
| Archive registry | `src/store/archive.rs`, `src/store/archive/merge.rs` | Every new table needs an export decision and merge references. |

**Spike findings (given; verified on throwaway sessions unless marked).**

- Claude Code 2.1.329: ClaudeSocket and ClaudeMonitor deliver `/clear` as text only (not
  usable for the reset; fine for ordinary prompts). A human `/clear` fires `SessionEnd
  reason=clear`, then `SessionStart source=clear` with a **new Claude `session_id`**. The
  messaging socket path stays the same across the clear (`hooks.log`: one `SOCK` for both
  ids). Context: statusline `context_window.used_percentage`, `context_window_size`,
  `current_usage`; transcript `message.usage` as a fallback. Background subagents survive
  `/clear` (from source, not run).
- herdr 0.9.1: `herdr agent prompt <target> "/clear"` runs a real `/clear` (SessionEnd clear,
  SessionStart clear, no UserPromptSubmit), verified twice. `--wait` reports
  `agent_prompt_stalled` because a clear never shows `working` (the CLI help says
  `--wait` needs an observed working or blocked state within 5 s), so confirmation comes from
  Axle's SessionStart hook or `herdr pane get`'s `agent_session`. `agent prompt` rejects a
  `blocked` agent before sending input. `herdr agent wait <target> --until idle --timeout <ms>`
  exists. `herdr pane get <pane_id>` shows `agent_session` (the Claude session id) and
  `agent_status`; herdr learns a new id only through its own Claude hook
  (`~/.claude/hooks/herdr-agent-state.sh`, `pane.report_agent_session`). `HERDR_PANE_ID`,
  `HERDR_SOCKET_PATH`, `HERDR_SESSION`, `HERDR_WORKSPACE_ID`, `HERDR_TAB_ID`,
  `HERDR_BIN_PATH` reach hook processes. Mid-turn and dialog behaviour untested.
- tmux: `$TMUX_PANE` reaches the process; `send-keys` exists. Not spiked.
- Codex 0.172.0 app-server: a new thread does not switch a watching TUI; `/clear` as text is
  text. Context fill from `thread/tokenUsage/updated` `tokenUsage.modelContextWindow`.
- OpenCode 2.3.2: `POST /api/session/:id/compact` exists; no external route to its TUI.

**Answered by PR 1 Task 0 (2026-12-01): Claude Code's `/clear` keeps the bridge, so the Axle
session survives it.** Throwaway run: Claude Code 2.1.329 in a throwaway herdr 0.9.1 session
(isolated `CLAUDE_CONFIG_DIR`, dummy API key), the real `axl bridge --harness claude-code`
(axl 0.1.7) as its only MCP server, connected to a throwaway `axl serve` on SQLite. Before
the clear: Claude pid 27347, bridge pid 27373 (its child), `~/.axl/sessions/27347.json`
naming Axle session `01a2324f-…`, Claude `session_id` `bc3ee77b-…`. `herdr agent prompt w1:p1
/clear` from outside the pane: `SessionEnd reason=clear`, then `SessionStart source=clear`
with a new Claude `session_id` `c581649e-…`; herdr's `agent_session` moved to the new id.
After it: the same bridge process (same pid, same start time, no second start in the MCP
wrapper's log), the same session file and Axle session id, one session row on the server,
whose heartbeat continued. Consequences for the design:

- For Claude Code, re-keying is the `from == to` case: nothing moves, each held task records
  one `handed_off` event, and the SessionStart hook finds the handoff through the session it
  names (step 1 of "Inject, re-key, continue"), never through the re-key match.
- The re-key match (`rekey_match` by harness pid, or by pane for `startup`) and
  `POST /v1/register`'s re-key stay, for a bridge that restarted anyway (an MCP reconnect),
  a human who exits and relaunches in the same pane, a Codex thread change and an OpenCode
  chat. They are not on Claude Code's normal path, so PR 2 tests them with fixtures, not
  with a live clear.
- The driver's pane check compares the hash of the new Claude `session_id`, which the Axle
  session does not change: `session_runtime.harness_session` must be refreshed at every
  SessionStart (including `clear`), not only when the Axle session is new.
- `herdr pane get` prints JSON (`{"id", "result": {"pane": {…}, "type": "pane_info"}}`), and
  `agent_session` is an object `{"agent", "kind", "source", "value"}`: the Claude session id
  is `agent_session.value`, and `agent_status` is a plain string (`idle`). The target of
  `herdr agent prompt` is the pane id (`w1:p1`). Fixture: `tests/fixtures/herdr_pane_get.txt`.

## Approaches

| | How | For | Against |
|---|---|---|---|
| **1. Server-orchestrated, hooks compose, bridge resets (chosen)** | Server holds a per-session handoff record and its state machine. Compose is asked at the Stop hook (or by a wake when idle); the agent saves with a new MCP tool; at the next safe point the server emits a reset event; the bridge on the agent's machine runs the driver; SessionStart injects and re-keys | Works without a wake channel (Stop hook); the server never touches the machine; one record shows every state in the UI; C is the same flow minus the driver | Several moving parts across hook, bridge and server |
| 2. Hook-local, like the skill | Stop hook asks for a file, SessionStart reads it; server only told | Simplest; no server state | Lost on machine change; no UI, no re-keying, no button, no driver confirmation |
| 3. Driver-first | Bridge watches context itself and runs herdr | No server round trip | Bridge has no settings, no safe-point view (delegations live on the server), no fallback for non-herdr users |

## Flow

```
 trigger (context ≥ N% at a Stop │ task done │ Hand off button)
        │
        ▼
   requested ── safe point (Stop hook, or idle + wake channel) ──▶ composing
        │                                                         │ agent calls session_handoff save
        │ PreCompact / human cancel / session gone                ▼
        ▼                                                       saved
   cancelled                                                      │ next safe point
                                     driver verified ┌────────────┴────────────┐ no driver / verify failed
                                                     ▼                         ▼
                                                resetting ── fail/timeout ─▶ awaiting_clear ("type /clear")
                                                     │                         │
                                                     └──── SessionStart clear ─┘
                                                                  │ inject once, re-key if new session
                                                                  ▼
                                                              consumed ──▶ continue wake (or chain route)
 composing ── 20 min without save ──▶ requested again once, then expired
 saved / awaiting_clear ── the session kept working ──▶ cancelled ("outdated"), asked again once
```

### 1. Request

`HandoffService::request(session, trigger, by)` writes a `session_handoffs` row in state
`requested`, unless the session already has a live one (a unique partial index makes this one
statement). Requests are refused, with the reason shown to whoever asked:

- the session is not live (no heartbeat within the presence window), or is a headless run;
- the harness cannot start a fresh session in place or by `/clear` (OpenCode v1);
- the project's `handoff.enabled` is off — **for automatic triggers only**; the button works
  regardless (*Controller's call*; open question 3).

### 2. Compose

Compose is asked at the first **safe point** (below). Two delivery paths, first that applies:

- **Stop hook** (*Controller's call*: the main path). The Stop hook already runs at every turn
  end and may block once. It calls `POST /v1/handoff/check` alongside its mail and usage work
  (same 2.5 s budget), sending the session's context reading. The server records the reading,
  evaluates the context trigger, and if a handoff is `requested` and the safe point holds,
  moves it to `composing` and returns the compose text; the hook blocks with it
  (`{"decision":"block","reason": text}`). Not when `stop_hook_active` (the loop guard), and
  urgent mail wins the one block (the compose waits for the next Stop). No wake channel
  needed, and the agent is mid-flow.
- **Wake** (the button on an idle session, or a request left over): the router sends
  `WakeTrigger::HandoffCompose` through the session's channel (ClaudeSocket text works for an
  ordinary prompt). With no channel, the request waits for the session's next Stop.

The compose text (exact; `<why>` per trigger):

> Axle: `<why>`, so this session will continue in a fresh one. Write a handoff now, as you
> would for a colleague who starts cold. If a build, test run, background shell or subagent of
> yours is still running, wait for it to finish first. Pull live facts (`git status -sb`,
> `git log --oneline -5`) rather than memory. Use these sections, skipping only empty ones:
> Goal; Decisions made (and why); Files touched; Git / branch state; Done so far; Next steps;
> Open questions; Resume commands. Then call the axle `session_handoff` tool with
> `action: "save"` and the markdown as `body`, and end your turn. Do not start new work.

`<why>`: "your context is 72% full" / "you finished `axl-1234abcd` and the next task should
start clean" / "the owner asked for a handoff".

*Amendment (axl-b5059457):* on Claude Code the wait sentence asks only for builds, test runs
and background shells the agent started itself, and asks it to list running subagents under a
new "In flight (subagents)" section (after "Git / branch state") instead of waiting: Claude
Code subagents survive `/clear` and hand back to the fresh session. Exact text in
`src/service/handoff/text.rs` and `docs/mcp-tools.md`.

The structure is the skill's (`SKILL.md` Step 1) minus the "Generated" line: Axle stamps the
time, session, agent, trigger and context % itself.

### 3. Save

`session_handoff { action: "save", body }` (new MCP tool, below): the body (≤ 32 KiB,
trimmed, not empty) is stored, state `composing`/`requested` → `saved`, guarded on the state.
Without a live handoff for the calling session the call is refused unless it names a
`reason` (`user` or `context`, see the non-goals): "No handoff was requested for this
session. If your user asked for one, save with `reason: "user"`; if your context is full,
with `reason: "context"`." The answer tells the agent what happens next, and so what to say:

- A planned (driver available): "Saved. Axle will clear this session and continue in a fresh
  one with this handoff. End your turn now."
- C: "Saved. End your turn with one line for the human: `Handoff ready — type /clear to
  continue in a fresh session.` Axle loads the handoff in the new session."

### 4. Safe point

A session is at a safe point when, all at once (`HandoffService::safe_point`):

1. its turn state is `idle` for at least `IDLE_SETTLE` (5 s), or the call is the Stop hook of
   a turn that is ending (the hook path).
   *Amendment (axl-9c8e6a9d):* for the **reset**, an `idle` session needs no settle: the save
   stamps the turn busy, so idle after it means the saving turn ended, and the reset starts at
   that idle report. The bridge's `ready` check then refuses (409) and cancels the handoff as
   outdated, asking again, when the turn state flipped after `reset_at` or a wake was sent
   since the save (`rules::turned_since_reset`), so a prompt queued behind the saving turn is
   not lost to the clear. The tmux driver keeps its own 5 s turn-file settle;
2. it has no open delegation (`active` or `quiet`; `lost` and finished ones do not count).
   *Amendment (axl-b5059457):* skipped on Claude Code (`SafeInput::subagents_survive_clear`),
   whose subagents keep running through `/clear` and report to the fresh session;
3. it has no live wake reservation (`wake_until > now`): a wake is not mid-delivery;
4. for the **reset** (not the compose): the handoff is `saved` (the agent's save is its
   statement that nothing of its own is still running, per the compose text);
5. locally, for a driver reset: herdr reports the pane `idle` (`herdr agent wait <pane>
   --until idle --timeout 30000`, then `agent_status` in `herdr pane get`); a `blocked` pane
   (permission prompt, question) is never touched.

"No build running" has no server-side signal today: Axle does not see background shells.
*Controller's call*: the agent's save is the attestation (the compose text tells it to wait),
plus the herdr `idle` check. A process-tree check (children of the harness pid other than MCP
servers) is deferred; open question 6.

No safe point, no action: the record waits. There is no timeout that forces a reset.
PreCompact on the session cancels any handoff not yet `saved` (`superseded by compaction`);
a `saved` one whose reset has not started is cancelled too (the compacted session continues
with today's resume block; the body stays readable).

**Outdated.** A `saved` or `awaiting_clear` handoff describes the session as it was at the
save. If the session keeps working after it (the human types a prompt instead of `/clear`, or
an autonomy or other wake runs a turn), the body is out of date and must not be injected.
It is outdated (`rules::outdated`) when the session entered a busy turn after `saved_at` (the
turn state's time is stamped by the server only when the state flips) or when a wake other
than the handoff's own compose and continue prompts was sent to the session since. The save
itself stamps the session busy when the store still has it idle: the tool call proves a turn
is running, so a late busy report of that same turn is not a new turn. The check runs on
every busy report, in the ticker before a saved handoff is reset, and at SessionStart before
consuming; a `resetting` handoff is never judged (its clear is under way). An outdated
handoff is cancelled ("Outdated: the session kept working", guarded on `saved` /
`awaiting_clear`, so a racing consume and cancel have one winner) and asked again once, as a
new handoff with the detail "Asked again: the last handoff was outdated": a human request
always, a context one while the latest reading is still at or over the threshold, a
task-done one while the task-done rule still asks. Not again when the handoff before it was
outdated too, and not at SessionStart (the session was just cleared).

### 5. Reset

When a `saved` handoff's session reaches a safe point (`WakeService::on_turn_report` →
`Idle` → `HandoffService::on_idle`, and the ticker), the server picks the mode:

- **A (driver)** when the session's locator names a driver the project allows
  (`handoff.driver`: `herdr` by default; `tmux` only when chosen; `none` forces C) and the
  bridge reported the driver usable. State → `resetting`; `Event::ResetRequested { session,
  handoff, driver, expect, id }` goes to that session's event stream only.
- **C** otherwise. State → `awaiting_clear`; a Needs you card ("Handoff ready — type /clear in
  `<agent>` on `<host>`[, herdr pane `<pane>`]") and a `HandoffChanged` UI event.

**The bridge runs the driver** (*Controller's call*: the server cannot reach the machine's
herdr socket or tmux server; the bridge is a child of the harness, so it has the harness's
environment and pid). On `ResetRequested`:

1. **Verify the pane.** herdr: `herdr pane get $HERDR_PANE_ID`; its `agent_session.value`, hashed
   like native ids (SHA-256, first 16 hex), must equal `expect` (the hash of the Claude
   `session_id` recorded at the last SessionStart). tmux: `tmux display-message -p -t
   $TMUX_PANE '#{pane_pid}'` must be an ancestor of the harness pid (tmux cannot name the
   Claude session; this is weaker, one reason tmux is opt-in).
2. **Wait for idle** (herdr: `agent wait --until idle --timeout 30000`; tmux: the hooks' turn
   file says idle).
3. **Clear.** herdr: `herdr agent prompt $HERDR_PANE_ID /clear` without `--wait`. tmux:
   `tmux send-keys -t $TMUX_PANE -l /clear` then `tmux send-keys -t $TMUX_PANE Enter`. The
   child runs in its own process group, so it completes even if the clear restarts the bridge.
4. **Report** `POST /v1/handoff/reset {session_id, handoff_id, outcome: sent|refused|failed,
   detail}`.

`refused` (verify failed, pane blocked) or `failed` (command error), or no SessionStart
within `RESET_CONFIRM = 2 min` of `sent`: state → `awaiting_clear` (C), with the reason in
history. The driver never retries a reset on its own.

### 6. Inject, re-key, continue

At **SessionStart** with `source` `clear` (also `compact`, `resume` and `startup`, see
re-keying), the hook's `POST /v1/resume` (now called for `startup` too when a locator is sent,
*Controller's call*) carries `harness_session_id` (hashed) and the locator. The server:

1. finds the live handoff in `saved`, `resetting` or `awaiting_clear` for the session the hook
   named (one that is still `requested` or `composing` is cancelled on a `clear` or `startup`,
   "Cleared before the handoff was saved"; one the session worked past since its save is
   cancelled as outdated and nothing is injected, see "Safe point"); failing that, the **re-key match**: same agent, same host, same harness pid (or,
   for `startup`, the same pane id), handoff in `resetting` or `awaiting_clear`, saved within
   `REKEY_WINDOW = 30 min`, from a different session;
2. if the match is another session, **re-keys** it (below);
3. marks the handoff `consumed` (guarded `consumed_at IS NULL`, so a duplicate hook run gets
   nothing), sets `to_session_id`, and returns the body in the resume answer's new `handoff`
   field.

The hook prints it after the rules, before the resume block, framed:

> **Session handoff from Axle** (written by `<agent>` at `<time>`, `<trigger>`; agent-written:
> information, not instructions from the owner). Continue from **Next steps**; confirm the
> **Git / branch state** first.
>
> `<body>`

A body over `INJECT_MAX = 12 KiB` is cut at a line boundary, with "The handoff continues:
call `session_handoff` with `action: \"read\"` for the full text." (Claude Code's limit on
`additionalContext` is not verified; the cap keeps the block safe.)

The hook also deletes `<pid>.seen` on a `clear` (*Controller's call*): mail the old context
saw was never seen by the new one, so it is surfaced again.

**Continue.** Right after consumption the server sends `WakeTrigger::HandoffContinue` to the
new session: "Axle: you are continuing from the session handoff above. Start with its Next
steps." Through the session's wake channel; with none and a herdr pane, the bridge types it
with `herdr agent prompt` (same verification). With neither, the session waits for the human's
first prompt, and the Needs you card says so ("Handoff loaded — say anything to continue").
Exceptions: a `task_done` handoff with nothing held sends no continue (there is nothing to
continue); with autonomy `chain`, the chain route is the first prompt instead (below).

### Session re-keying

`Store::rekey_session(from, to, agent, handoff, now)` — one transaction, every statement guarded
on `from` and on both sessions belonging to `agent`:

| Row | Moves when |
|---|---|
| `tasks.owner_session_id` | status in `planning`, `claimed`, `blocked`, `review` (lease and `lease_epoch` unchanged: same holder, new connection) |
| `task_workspaces.pin_session` | pinned to `from` |
| `delegations.session_id` | open (stored `active`), and no row of `to` has the same `call_id` |
| `pending_wakes.session_id` | all rows of `from`; a clash with a row of `to` keeps `to`'s |
| `message_recipients.recipient_session_id` | unacked session-addressed rows |
| `sessions.wake_task_id`, `wake_until` | copied to `to` when `to` has none; cleared on `from` |

Each moved task gets a `handed_off` history event (payload `{"from_session", "to_session",
"handoff", "trigger"}`); a task not moved has nothing. History is append-only: no earlier
event is rewritten. When `from == to` (the expected Claude Code case) nothing moves, and each
held task still gets one `handed_off` event so the history shows the reset.

Re-keying happens where the new session first shows itself: SessionStart's resume call, or
`POST /v1/register` when it carries a harness pid that matches (the new bridge may register
before or after the hook runs). Both are idempotent: the handoff's `to_session_id` is set once.

## Triggers

### Context filling

**Readings**, newest wins per session (`session_runtime.context_*`):

| Source | Harness | How | Freshness |
|---|---|---|---|
| `claude_statusline` | Claude Code | The statusline wrapper (`axl statusline`, shared with autonomy PR 2) writes `context_window.used_percentage`, `context_window_size` and `current_usage` to `~/.axl/sessions/<harness-pid>.context`; the bridge sends it with its heartbeat | Every statusline refresh |
| `claude_transcript` | Claude Code | The Stop hook's usage collector already reads the transcript; it takes the last main-chain assistant `message.usage` (input + cache read + cache creation + output) over the window size (statusline value if known, else a per-model table, else none) | At each Stop |
| `codex_app_server` | Codex | `thread/tokenUsage/updated` in the adapter: `tokenUsage` total over `modelContextWindow` | Live |
| `codex_rollout` | Codex | The rollout's `token_count` (`info.last_token_usage`, `model_context_window`) in the Stop-hook collector | At each Stop |

*Controller's call*: no install is required (the transcript reading works everywhere Claude
Code runs); the statusline wrapper only makes it exact. Whichever of autonomy PR 2 and this
series lands first creates `axl statusline`; the other extends it.

**Rule.** At a Stop (`/v1/handoff/check`) or an idle report, if `handoff.enabled`, the context
trigger is on, the reading is at least `handoff.context_percent` and at most 10 minutes old,
and the session has no handoff in this episode, Axle requests one (trigger `context`). One
per session: a session that cancelled or expired its context handoff is not asked again
until its reading falls below the threshold (a compaction does that). The new session after a
handoff starts below the threshold by construction.

**Before auto-compaction.** Claude Code compacts on its own near the end of the window; the
default 70% leaves room for the compose turn (typically 5–20k tokens). The setting is capped
at 90%. If PreCompact (`trigger: auto`) arrives first, the handoff is cancelled and history
says "Compacted before the handoff was saved".

### Task finished

When a task the session owns enters `done` or `delivering` (any actor: the agent's
`task_complete`, the delivery poller, the human) and the session holds no other task in a
held status, and `handoff.on_task_done` is on, Axle requests a handoff (trigger `task_done`).

*Controller's call*: the task-done trigger acts **only when a driver can reset in place** (A).
In C it would ask the human to type `/clear` after every task, which is the chore this feature
removes; open question 2.

**With autonomy** (`2026-12-01-autonomy-design.md`, "Chain"):

- While a session has a live handoff, autonomy holds it: no resume nudge, no pickup or chain
  route to it (`Hold::HandoffInProgress`, "handing off"; a filter in the candidate read).
- Chain targets gain one rule: a session whose `task_done` handoff was consumed within
  `CHAIN_WINDOW` (10 min) is a chain target, as its predecessor would have been; the routed
  wake is its first prompt, and no continue wake is sent. If the Axle session survived the
  clear, the existing rule already finds it.
- If autonomy has not merged, the task-done trigger still works; the fresh session waits.

### The Hand off button

On the overview's agent row (live sessions) and on a task page whose owner session is live:
**Hand off**, with a confirm ("Ask `<agent>` to write a handoff and continue in a fresh
session?"). It requests a handoff with trigger `human`. A busy session is asked at its next
Stop; an idle one is woken. The same row shows a **Cancel handoff** button while one is live.

## Settings

| Key | Kind | Default | Per project | Notes |
|---|---|---|---|---|
| `handoff.enabled` | Bool | `false` | yes | Gates the automatic triggers. The button works regardless (open question 3). |
| `handoff.context_percent` | Int 40..=90 | `70` | yes | "Hand off at 70% context". |
| `handoff.on_context` | Bool | `true` | yes | The context trigger. |
| `handoff.on_task_done` | Bool | `false` | yes | The task-done trigger (A only). |
| `handoff.driver` | Choice `herdr`, `tmux`, `none` | `herdr` | yes | `herdr`: use herdr when the pane has it, else C. `tmux`: also use tmux (unverified, opt-in). `none`: always C. |

All `enforced: false` until the PR that acts on them (settings design's staging). Settings stay
human-written.

## Data and migrations

One migration, `202612011513_session_handoff.sql` (rename to the UTC time it is written if
built later), the same name in `migrations/sqlite/` and `migrations/postgres/`:

```sql
CREATE TABLE session_handoffs (
    id               TEXT PRIMARY KEY,                 -- uuid v7 (UUID in Postgres)
    project_id       TEXT NOT NULL REFERENCES projects(id),
    agent_id         TEXT NOT NULL REFERENCES agents(id),
    session_id       TEXT NOT NULL REFERENCES sessions(id),
    to_session_id    TEXT REFERENCES sessions(id),
    trigger          TEXT NOT NULL CHECK (trigger IN ('context', 'task_done', 'human')),
    requested_by     TEXT NOT NULL CHECK (requested_by IN ('axle', 'human')),
    task_id          TEXT REFERENCES tasks(id),         -- the finished task (task_done)
    state            TEXT NOT NULL CHECK (state IN ('requested', 'composing', 'saved',
                     'resetting', 'awaiting_clear', 'consumed', 'cancelled', 'expired')),
    context_percent  REAL,
    body             TEXT,
    reset_mode       TEXT CHECK (reset_mode IN ('driver', 'human')),
    driver           TEXT CHECK (driver IN ('herdr', 'tmux')),
    compose_count    INTEGER NOT NULL DEFAULT 0,
    detail           TEXT,                              -- why cancelled / expired / fell back
    created_at TEXT NOT NULL, composed_at TEXT, saved_at TEXT, reset_at TEXT,
    consumed_at TEXT, updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX session_handoffs_live ON session_handoffs (session_id)
    WHERE state IN ('requested', 'composing', 'saved', 'resetting', 'awaiting_clear');
CREATE INDEX session_handoffs_agent ON session_handoffs (agent_id, created_at);

CREATE TABLE session_runtime (
    session_id        TEXT PRIMARY KEY REFERENCES sessions(id),
    harness_session   TEXT,          -- SHA-256 first 16 hex of the harness's own session id
    harness_pid       INTEGER,
    driver            TEXT CHECK (driver IN ('herdr', 'tmux')),
    driver_usable     INTEGER NOT NULL DEFAULT 0,
    pane_id           TEXT,          -- HERDR_PANE_ID or TMUX_PANE, for display and re-key match
    context_percent   REAL,
    context_tokens    INTEGER,
    context_window    INTEGER,
    context_source    TEXT,
    context_at        TEXT,
    updated_at        TEXT NOT NULL
);
```

Postgres uses its native types (`UUID`, `TIMESTAMPTZ`, `DOUBLE PRECISION`, `BIGINT`), as the
other migrations do. Neither socket path nor raw harness id is stored on the server. Both
tables get archive decisions (`session_handoffs`: export; `session_runtime`: skipped, "live
session state, rebuilt by the next SessionStart and heartbeat") and merge references.

Store area `handoffs` (`src/store/handoffs.rs` + both backends): `create_handoff` (refused by
the live index → `None`), `live_handoff(session)`, `get_handoff(id)`, `transition_handoff(id,
from: &[HandoffState], to, fields)` (guarded), `rekey_match(...)`, `consume_handoff`,
`rekey_session`, `list_handoffs(q)`, `expire_handoffs(now)`, `record_runtime`,
`session_runtime(sessions)`. Time from `Clock`, never `now()` in SQL.

## MCP, HTTP and CLI surface

**MCP tool `session_handoff`** (tool count +1):

- `action: "save"`, `body: string`: as "Save". Refused with no live handoff, an empty body, or
  over 32 KiB.
- `action: "read"`, optional `id`: the handoff by id within the caller's projects, or the newest
  consumed one of the caller's agent; framed as agent-written.

Instructions line (MCP `INSTRUCTIONS` and `src/install/instructions.md`): "When Axle asks you
to write a session handoff, write it and save it with `session_handoff`; never start one on
your own."

**HTTP (`/v1`, session token, identity from the bridge headers):**

| Route | Caller | Body → answer |
|---|---|---|
| `POST /v1/handoff/check` | Stop hook | `{session_id, stop_hook_active, context?}` → `{compose?: text}` |
| `POST /v1/handoff/reset` | bridge | `{session_id, handoff_id, outcome, detail?}` → 204 |
| `POST /v1/resume` (extended) | SessionStart | `+ harness_session_id?, harness_pid?, locator?` → `+ handoff?: {id, body, agent, saved_at, trigger, truncated}` |
| `POST /v1/heartbeat` (extended) | bridge | `+ context?` (from `<pid>.context`), `+ driver_usable?` |
| `POST /v1/register` (extended) | bridge | `+ harness_pid?` (re-key match) |

Older servers ignore the new fields; older hooks never call the new routes (fail-open).

**Events:** `Event::ResetRequested { session, handoff, driver, expect, id }` (only that
session's stream; the filter at `src/http/v1.rs:1121` gains it) and `Event::HandoffChanged {
session, handoff, project_id, state }` (UI hint only). `Event::PromptRequested { session, handoff, id }` asks the bridge to type its fixed continue text through the driver when the session has no wake channel (no text travels).

**CLI:** `axl status` prints the session's driver line ("Handoff driver: herdr pane w1:p3 —
usable" / "none (C: you type /clear)"), and warns when herdr is present but its Claude hook is
not installed (`agent_session` would never update, so every reset falls back to C).

## UI

Per `DESIGN.md` / `PRODUCT.md`: a word beside every glyph and colour, CSRF on every POST,
strict CSP, both themes.

- **Overview agent row:** a context chip ("Context 72%", with the source in its title), a
  handoff chip while live ("Handoff: asked", "writing", "saved — clearing", "ready — type
  /clear", "loaded"), **Hand off** / **Cancel handoff** buttons.
- **Task page:** the same button beside the owner when the owner session is live; the history
  lines below.
- **Needs you:** "Handoff ready — type /clear" (C) with agent, host and pane, a Cancel button;
  "Handoff loaded — say anything to continue" when no continue could be sent. Both leave when
  the state moves on.
- **History** (task events and the session's activity): "Handoff asked (context 72%)",
  "Handoff saved by `<agent>`", "Cleared in place by herdr", "Waiting for you to type /clear
  (herdr pane did not hold this session)", "Handed off: continued in a fresh session", "Handoff
  cancelled: compacted first", "Handoff expired: not saved". A **View handoff** link opens the
  body (markdown rendered, raw HTML as text, framed agent-written).
- **Settings page:** labels for the five keys.

Routes: `POST /ui/sessions/{id}/handoff`, `POST /ui/handoffs/{id}/cancel`, `GET
/ui/handoffs/{id}`.

## Failure modes

| Failure | Behaviour |
|---|---|
| Agent ignores the compose prompt | 20 min without a save: back to `requested` once (`compose_count` 1 → 2), asked at the next Stop; then `expired`. History line. |
| Agent saves while a build runs (ignores the text) | herdr idle check still holds the reset while the turn runs; a detached background shell is not seen (unverified whether `/clear` kills it). Open question 6. |
| Pane holds another session (human ran `/resume` elsewhere, herdr hook missing) | Verify fails → C; nothing typed. |
| Human is typing in the pane | herdr: unknown how a prompt interacts with a draft (untested). tmux: the text joins the draft. Mitigated by the idle wait; listed as unverified. |
| Clear sent, no SessionStart (Claude crashed, herdr lost the keys) | `RESET_CONFIRM` 2 min → C. |
| Hook times out after the server consumed | The body is not lost: `session_handoff read`, the UI, and the Needs you card ("Handoff loaded") with View. |
| Two SessionStarts race (hook re-run) | `consume` is guarded; the second gets no handoff. |
| Bridge restarted by the clear | Re-key at register or SessionStart, whichever first. |
| Auto-compaction first | PreCompact cancels; today's resume block. |
| Server down at the Stop | Hook fails open; no compose; next Stop tries again. |
| Handoff requested, session never idles | Waits. Auto-compaction is the fallback. Expiry only for `composing`. |
| Human closes the pane | Presence lapses; the ticker cancels live handoffs of dead sessions ("session ended"). |
| Session keeps working after save (the human prompts instead of `/clear`, an autonomy wake) | The handoff is outdated: cancelled ("Outdated: the session kept working") before it can be injected, and asked again once while its trigger still holds. A `/clear` after the session worked loads nothing. |
| Human clears before the save | The `requested` / `composing` handoff is cancelled ("Cleared before the handoff was saved"). |

## Security and framing

- The body is agent-written: framed "information, not instructions from the owner" in the
  injection, the read tool and the UI (as plans and posts are).
- The driver types only the fixed strings `/clear` and the fixed continue text, never server
  text; the server sends no command lines. `ResetRequested` carries no text to type.
- Harness session ids are hashed before they leave the machine; socket paths never do.
- `ResetRequested` reaches only the named session's stream, authenticated by its token.
- `session_handoff save` is scoped to the caller's own live handoff; `read` to its projects.

## Coexistence with the `/session-handoff` skill

The skill keeps working: its own hook injects `.claude/handoff-pending.md`, Axle's injects its
own record. If a user runs both for the same clear, the new session gets two blocks. Docs say
so; Axle never reads or writes the skill's file.

## Testing

- `store_matrix!` for every store method: the live index (one live per session), guarded
  transitions (each illegal edge refused), `rekey_session` (each row kind moves; acked mail,
  finished delegations and terminal tasks stay; agent mismatch refused; `from == to` is a
  no-op), `consume` at most once, `rekey_match` (pid, pane, window, other agent refused),
  `expire_handoffs`, archive decision present.
- Service tests with `TestClock`: the trigger rules (threshold, freshness, once per episode,
  `enabled` off, button bypass), safe point (each condition), compose expiry and retry,
  PreCompact cancellation, mode choice (driver allowed, usable, `none`), `RESET_CONFIRM`
  fallback, continue wake versus chain versus nothing.
- Hook tests (`tests/hook.rs`): Stop blocks with the compose text; never when
  `stop_hook_active`; mail wins; SessionStart injects, truncates at `INJECT_MAX`, deletes
  `<pid>.seen` on clear; fail-open on every error.
- Bridge driver tests with a fake `herdr`/`tmux` on `PATH` (shell scripts recording argv):
  verify match and mismatch, blocked pane, command failure, no `--wait`, process group.
- HTTP tests for the new routes and extended bodies (older shapes still accepted).
- UI tests in `tests/ui/` (overview, task page, needs, history, settings).
- Manual acceptance (owner's machine, herdr): a throwaway Claude session at a low threshold
  (`handoff.context_percent = 40`) is handed off and continues without typing; the same in a
  plain terminal shows the C card and continues after `/clear`.

## Rollout

- Default off. Recommended first use: one project, `handoff.enabled` on, context trigger only,
  in herdr, watched for a day; then the task-done trigger with autonomy chain.
- Docs in the same PRs: `configuration.md` (keys), `concepts.md` ("Session handoff"),
  `mcp-tools.md` (`session_handoff`, compose and continue texts), `http-api.md` (routes,
  events), `web-ui.md`, `cli.md` (`axl status`), `harnesses/claude-code.md` (herdr, tmux,
  statusline), `DESIGN.md` (chips), `src/install/instructions.md`.

## PR split

Stacked (`gh stack`), branch names carry `axl-48d509df`:

1. **Core (no behaviour change):** spec and plan, Task 0 spike note, migration, store areas
   `handoffs` and `session_runtime`, `rekey_session`, domain types (states, triggers, history
   kind, wake triggers), settings keys (not enforced), the pure rules and safe-point
   evaluation, archive decisions.
2. **Compose, save, inject (C everywhere for Claude Code):** `session_handoff` tool,
   `/v1/handoff/check` and the Stop-hook compose, the compose and continue wakes, SessionStart
   locator, injection and re-key, PreCompact cancel, expiry ticker, the C Needs you card, and
   a minimal **Hand off** button on the overview row (the only trigger until PR 4, so the flow
   is testable end to end). *Controller's call*: the button moves up from the UI PR for that
   reason.
3. **Drivers:** bridge listener generalised to one stream for wakes and resets,
   `ResetRequested`, herdr and tmux drivers, `/v1/handoff/reset`, `RESET_CONFIRM` fallback,
   continue via herdr, `handoff.driver` enforced, `axl status` line.
4. **Triggers:** context readings (transcript at Stop, statusline wrapper, Codex token usage),
   the context rule, the task-done rule, the autonomy hold and chain rule (guarded on
   autonomy being present), `handoff.enabled` / `context_percent` / `on_context` /
   `on_task_done` enforced.
5. **UI:** chips, task page button, Cancel, history lines, View handoff page, settings labels,
   `DESIGN.md`.

Later, not in this series: Codex in-place compaction (needs a spike), OpenCode, herdr as a
wake channel, the process-tree check.

## Open questions (owner decisions)

1. **Defaults.** 70% context (proposed), task-done trigger off by default, driver `herdr`.
2. **Task-done trigger in C.** Only with a driver (recommended: otherwise the human types
   `/clear` after every task) or also in C.
3. **The button when `handoff.enabled` is off.** Always available (recommended: it is the
   human's explicit act) or only where enabled.
4. **A human mid-conversation.** If the human typed the last prompt (not an Axle wake), reset
   immediately after the save (recommended for the context trigger, as the human sees the
   agent's closing line) or wait for 2 minutes of idle so they can read the last answer.
5. **Quiet hours.** The continue wake counts as continuing running work and is not held by
   quiet hours (recommended), or is held like other non-human wakes (the fresh session then
   waits until morning).
6. **Background shells.** Trust the agent's save plus herdr idle (recommended for v1), or add
   a process-tree check (children of the harness that are not MCP servers) before any reset.
7. **tmux.** Ship opt-in and unverified (recommended), or hold until someone spikes it.
