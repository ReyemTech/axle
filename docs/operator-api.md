# Operator API

`/v1/operator` is Axle's stable HTTP API for acting as you: a phone app, a script or another
client does what the web UI does, without a browser session and without being an agent. The
rest of `/v1` is internal to the bridge and the hooks and may change between releases.

The machine-readable description is `GET /v1/openapi.json` (OpenAPI 3.0, no token needed).
It and the router are built from one route table, so every route below is in it with its
query parameters, its JSON body, its answer and its least role (`x-axl-min-role`).

## Tokens and roles

Only an operator token reaches these routes, sent as `Authorization: Bearer axl_…`. A
browser's UI session cookie is ignored, so there is no CSRF check. (The web UI reaches the
same route table at `/ui/api/v1/operator/…` with its session cookie only, as the owner, a
write needing `X-CSRF-Token` and a same-origin `Origin`; that mount reads no bearer token.
See [the web UI](web-ui.md#react-ui).) Get one by pairing a phone
on the Tokens page (**Devices**, a `device` token) or with the device login
(`POST /v1/login/start` with `"purpose": "operator"`, approved on `/ui/connect`, which picks
the role); see [the HTTP API](http-api.md#post-v1enroll). Revoking the token on the Tokens
page (or `POST /v1/token/revoke` with it) refuses the next request.

Each route takes a least role. A token below it gets 403 `{"error":"insufficient_role"}`.

| Role | May |
|---|---|
| `teammate` | Read: who it is, projects, tasks, a task with its plan, history and thread, its subtasks, its history page by page, its checks, what a bulk Start or Plan this would do, Needs you, your inbox, settings, autonomy, usage, stats, whether wake-ups are paused. |
| `device` | Everything a teammate may, plus read direct agent chats and act as you: create tasks, post, approve plans and ask for changes, approve, decline and answer work requests, start, plan, park, reprioritise, cancel and ack tasks (backlog tasks several at once too), act on the task page's panels (link and unlink a PR, advance a stage, recheck, revise the estimate, add a project, link tasks and move one under a parent, decide a spec change, stop a plan's automatic approval, cancel a reset continuation, pause auto-merge or approve a high-risk PR, ask the owner session to hand off), dispatch tasks to an explicitly selected eligible agent or fleet destination, wake an agent about a task without reassigning it, merge a stack's ready PRs and approve high-risk ones, send and archive mail, snooze and restore Needs you cards, pause wake-ups, write and reset settings, turn a project's autonomy off or wake its waiting tasks. |
| `owner` | Everything a device may, and list and revoke paired devices, rename and hide projects. |

What a stolen device token can and cannot do is in
[the threat model](operator-api-threat-model.md).

## What it records

Every route runs the same service code as the matching web UI action, as you. What a request
writes (task events, messages, tasks) records the device's token, so the task page's history
says **you, via** *the device's label*, and `GET /v1/operator/tasks/{id}` gives each event's
`via`. Writes refresh the autonomy status as the UI's do.

## Errors

Every error is `{"error": "<text>"}`.

| Status | When |
|---|---|
| 400 | A body that is not the JSON the route takes. |
| 401 | No live operator token. |
| 403 | `insufficient_role`, or `wrong_token_kind` (not an operator token). |
| 404 | `unknown task`, `unknown project`, `unknown device`, … |
| 409 | The state does not allow it, or what you read changed: `plan_changed` (a newer plan was submitted), `request_changed` (the request moved past the version you read), `spec_change_changed` (the spec change you read was replaced or decided), `owner_changed` (another session holds the task), `card_changed` (the Needs you card is not the situation you saw), `task_not_dispatchable`, `target_ineligible`, `request_id_reused` (a dispatch, wake or merge request id was reused with a changed task, target or fingerprint), and for Merge `not_ready`, `approval_required`, `merge_unavailable` and `merge_in_progress` (see [Merge](#merge-a-ready-stack)), and `bulk_in_progress` (see [Several backlog tasks at once](#several-backlog-tasks-at-once)), and for a Queue rank `queue_changed` and `not_open` (see [Board and Queue](#board-and-queue)). A reused id does not perform a second action. |
| 422 | A value the action cannot use (an empty title, an unknown priority, a setting value the key refuses). |

Stale guards are not optional: a plan decision names the plan you read (`plan`), a request
decision or reply the task version you read (`version`), a snooze the card's `fingerprint`, a
spec change decision the proposal you read (`proposal`), a reset-continuation cancel its
`wait_id`.

## Routes

Ids are UUIDs; `{id}` of a project also takes its key (`github.com/acme/web-app`). Times are
RFC 3339.

| Route | Least role | Body | Answer |
|---|---|---|---|
| `GET /v1/operator/me` | `teammate` | | `Me`: token id, label, role, scope |
| `GET /v1/operator/projects` | `teammate` | | `Projects` |
| `GET /v1/operator/tasks` | `teammate` | query `project`, `status`, `priority`, `title`, `after`, `limit` | `Tasks`, with `next` for the next page |
| `GET /v1/operator/tasks/{id}` | `teammate` | | `TaskDetail`: the task (with `size`, `requirements`, `owner_session_id`), its latest plan, its last 100 events, its thread, its other `projects`, its `related` links, its `prs` (each with `auto_merge_paused`), the owner session's pending `limit_continue` (`wait_id`, `continue_at`) and live `handoff` id, a claimed task's `pending_spec_change` (`proposal`, `at`, `reason`, `proposer_agent_id`, the `proposed` specs and the approved `current` ones), the latest plan's `plan_specs`, and `agents` (`id`, `host`, `harness` of the holder and every agent its events and thread name). The task carries `plan_only` (Plan this), `lease_expires_at` and, while blocked, `block` (`reason`, `since`, `waiting_on`: `human`, `task` or `external`, `waiting_task_id`, `waiting_external`, `unblock`) |
| `GET /v1/operator/tasks/{id}/children` | `teammate` | | `Tasks`: its subtasks |
| `GET /v1/operator/tasks/{id}/events` | `teammate` | query `before` (the previous page's `next`), `limit` (default 100, at most 500) | `Events`: its history, newest first, with `next` for the older page; a `before` that is no event id is a 422 |
| `GET /v1/operator/tasks/{id}/checks` | `teammate` | | `Checks`: the newest `axl check` run and its rules; `state` is `current`, `stale` (of another head), `none` (a push, no check), `unpushed` or `absent` |
| `GET /v1/operator/tasks/{id}/dispatch-targets` | `device` | | `DispatchTargets`: eligible live agent sessions and online fleet nodes for this task |
| `GET /v1/operator/tasks/{id}/merge` | `teammate` | | `MergeStatusView`: whether the stack holding the task's PR is ready to merge, and a run's progress |
| `GET /v1/operator/backlog` | `teammate` | query `project` (id or key; absent: every project) | `Backlog`: the [Backlog page's](web-ui.md#backlog) rows, a section per project (see [The backlog](#the-backlog)) |
| `GET /v1/operator/backlog/bulk` | `teammate` | query `action` (`start` or `plan`), `ids` (comma-separated, at most 50) | `BulkPreview`: what the action would do to each task; changes nothing |
| `GET /v1/operator/board` | `teammate` | query `project` (id or key), `priority` | `Board`: every column with all its cards; see [Board and Queue](#board-and-queue) |
| `GET /v1/operator/queue` | `teammate` | query `project` (id or key) | `Queue`: open tasks by priority, in pick order |
| `GET /v1/operator/needs` | `teammate` | | `Needs`: the cards Needs you shows now (`needs`), and the `snoozed` and `dismissed` ones (`HiddenNeedView`: `key`, `until`). A `ready-to-merge` card has `merge`, a `spec-change` card `pending_spec_change`, a stalled or held-task card `stall` (`kind`, `id`, `can_redispatch`), a source card `change_id`, a reply card `reply_to` and `reply_subject`; every card has `href`, the classic page it is about |
| `GET /v1/operator/inbox` | `teammate` | query `project`, `limit` | `Inbox`: your unarchived mail |
| `GET /v1/operator/settings` | `teammate` | query `project` (a key) | As [`GET /v1/settings`](http-api.md#get-v1settings) |
| `GET /v1/operator/autonomy` | `teammate` | query `project` (a key) | As [`GET /v1/autonomy`](http-api.md#get-v1autonomy) |
| `GET /v1/operator/usage` | `teammate` | query `days` (default 7) | `Usage`: the total and by project |
| `GET /v1/operator/usage/breakdown` | `teammate` | query `days` (default 7, at most 366), `group` (`day` default, `project`, `model`, `harness`, `host`) | `UsageBreakdown`: one row per UTC day (oldest first) or per value (most expensive first); each row's `estimated_cost_micros` is the subscription estimate |
| `GET /v1/operator/stats` | `teammate` | | `Stats`: tasks by status, unread mail |
| `GET /v1/operator/wake-pause` | `teammate` | | `WakePauseState` (`paused`): whether wake-ups are paused, for every project in the scope |
| `GET /v1/operator/events` | `teammate` | header `Last-Event-ID` | `text/event-stream` of `PublicEvent`; see [Events](#events) |
| `GET /v1/operator/chats` | `device` | query `agent`, `before`, `limit` | `Chats`: direct human–agent messages with a `next` cursor |
| `GET /v1/operator/chats/agents` | `device` | | `ChatAgents`: Chat's agent list; see [Direct chats](#direct-chats) |
| `GET /v1/operator/chats/agents/{id}` | `device` | query `before` | `ChatConversation`: the agent and a page of the conversation, oldest first |
| `POST /v1/operator/chats/agents/{id}/read` | `device` | `Empty` | `ChatRead` (`read`): how many of the agent's newest messages it marked read |
| `POST /v1/operator/tasks` | `device` | `CreateTask` | `TaskView` |
| `POST /v1/operator/tasks/{id}/post` | `device` | `Post` | `MessageView` |
| `POST /v1/operator/tasks/{id}/answer` | `device` | `HumanQuestionAnswer` (`revision`, `answer`, optional `note`) | `TaskView`; adds a task-thread message and resumes its owner, 409 if stale |
| `POST /v1/operator/tasks/{id}/plan/approve` | `device` | `PlanApprove` (`plan`, `option`, `note`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/plan/changes` | `device` | `PlanChanges` (`plan`, `note`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/request/approve` | `device` | `RequestDecision` (`version`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/request/decline` | `device` | `RequestDecision` (`version`, `note`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/request/reply` | `device` | `RequestReply` (`version`, `body`); wakes the requester | `MessageView` |
| `POST /v1/operator/tasks/{id}/start` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/dispatch` | `device` | `DispatchRequest` (`request_id`, `target`) | `DispatchAccepted` |
| `POST /v1/operator/tasks/{id}/wake` | `device` | `ForceWakeRequest` (`request_id`, `target`, `agent`) | `ForceWakeAccepted` (see [Wake an agent](#wake-an-agent-about-a-task)) |
| `POST /v1/operator/tasks/{id}/merge` | `device` | `MergeRequest` (`request_id`, `fingerprint`, `approve_high_risk`) | `MergeAccepted` |
| `POST /v1/operator/tasks/{id}/merge/approve` | `device` | `MergeApprove` (`fingerprint`) | `MergeApproved`: the high-risk PRs approved for auto-merge |
| `POST /v1/operator/tasks/{id}/merge/cancel` | `device` | none | `Done` |
| `POST /v1/operator/queue/rank` | `device` | `QueueRank` (`task`, and `after`/`before`, or `position`, or `clear`; `project`) | `QueueRanked`: the task, its place and its group's size; see [Board and Queue](#board-and-queue) |
| `POST /v1/operator/backlog/bulk` | `device` | `BulkRequest` (`request_id`, `action`, `ids`) | `BulkResult`: each task's outcome and the counts |
| `POST /v1/operator/tasks/{id}/plan-this` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/backlog` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/rank` | `device` | `SetRank` (`after`, `before`, `clear`, `project`) | `TaskView`: a backlog task moved among its siblings, or its rank cleared; 409 `rank_changed` when the list moved meanwhile, `not_in_backlog` for any other task |
| `POST /v1/operator/tasks/{id}/priority` | `device` | `SetPriority` | `TaskView` |
| `POST /v1/operator/tasks/{id}/cancel` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/ack` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/mark-done` | `device` | `MarkDone` (`note`, optional): Complete anyway. A delivering task skips its remaining stages, the note posted into its thread first; a task already done is returned as it is | `TaskView` |
| `POST /v1/operator/tasks/{id}/reopen` | `device` | none: Back to open (force release); an open task is returned as it is | `TaskView` |
| `POST /v1/operator/tasks/{id}/pr` | `device` | `LinkPr` (`url`); a URL that is no PR is a 422 | `TaskView` |
| `POST /v1/operator/tasks/{id}/pr/unlink` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/advance` | `device` | none: a delivering task moves to its next enabled stage; else 409 | `TaskView` |
| `POST /v1/operator/tasks/{id}/recheck` | `device` | none: the delivery engine observes the PR's repo now; 409 without a GitHub source or PR | `Done` |
| `POST /v1/operator/tasks/{id}/estimate` | `device` | `Estimate` (`size`, `rationale` when it changes, `requirements`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/projects` | `device` | `AddProject` (`project`: id or key) | `TaskView` |
| `POST /v1/operator/tasks/{id}/related` | `device` | `AddRelated` (`task`, `kind`: `relates`, `follow-up`, `duplicate`, `blocked-by` or `blocks`, optional `until`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/related/{other}/remove` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/parent` | `device` | `SetParent` (`parent`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/spec-change/approve` | `device` | `SpecChangeDecision` (`proposal`: `pending_spec_change.proposal` as you read it, `note`) | `TaskView`; 409 `spec_change_changed` if stale |
| `POST /v1/operator/tasks/{id}/spec-change/reject` | `device` | `SpecChangeDecision` | `TaskView` |
| `POST /v1/operator/tasks/{id}/plan/stop` | `device` | `PlanStop` (`plan`) | `PlanStopped`: `outcome` `stopped`, `already_approved` or `nothing_pending` |
| `POST /v1/operator/tasks/{id}/limit-continue/cancel` | `device` | `LimitContinueCancel` (`wait_id`) | `Done`; 409 if it already ended |
| `POST /v1/operator/tasks/{id}/auto-merge` | `device` | `AutoMergePause` (`pr`, optional `repo`, `paused`) | `Done`; 422 while auto-merge is off for the project |
| `POST /v1/operator/tasks/{id}/auto-merge/approval` | `device` | `AutoMergeApproval` (`pr`, optional `repo`, `approved`): one high-risk PR's approval, or its withdrawal | `Done` |
| `POST /v1/operator/tasks/{id}/handoff` | `device` | `HandOff` (optional `session`: the `owner_session_id` you read): asks the owner session for a session handoff | `Done`; 409 `owner_changed`, or the refusal in words |
| `POST /v1/operator/tasks/{id}/handoff/cancel` | `device` | none: cancels the owner session's live handoff | `Done`; 409 if none is live |
| `POST /v1/operator/messages` | `device` | `SendMessage` (`to`: `project:<id>`, `agent:<id>` or `task:<id>`) | `MessageView` |
| `POST /v1/operator/inbox/{id}/archive` | `device` | none | `Done` |
| `POST /v1/operator/needs/hide` | `device` | `NeedsHide` (`key`, `fingerprint`, `for`: `1h`, `4h`, `tomorrow`, `1w` or `dismiss`) | `Done` |
| `POST /v1/operator/needs/unhide` | `device` | `NeedsUnhide` (`key`) | `Done` |
| `POST /v1/operator/sources/pending/{id}/approve` | `device` | none; `{id}` is a `source-install` or `plugin-commit` card's `change_id` | `Done`: the install approved (a plugin commit card is closed); 404 if no longer open, 409 `card_changed` if the source moved |
| `POST /v1/operator/sources/pending/{id}/reject` | `device` | none | `Done`: the install rejected, or a plugin commit card marked resolved |
| `POST /v1/operator/sources/updates/{id}/approve` | `device` | none; a `source-update` or `source-auto-updated` card's `change_id` | `Done`: the update pinned, or the automatic one kept; 404, 409 `card_changed` as above |
| `POST /v1/operator/sources/updates/{id}/reject` | `device` | none | `Done`: the served commit stays, an automatic update is reverted |
| `POST /v1/operator/stalls/{kind}/{id}/redispatch` | `device` | none; `{kind}` and `{id}` from the card's `stall` | `Done`: a high-importance note asks the agent to dispatch the delegation again from its saved brief; 422 for a task |
| `POST /v1/operator/stalls/{kind}/{id}/release` | `device` | none | `Done`: a task is force released, a delegation marked lost |
| `POST /v1/operator/done/ack` | `device` | `DoneAck` (`ids`) | `Done`: exactly the listed finished tasks marked seen; one id that does not parse refuses them all (422) |
| `POST /v1/operator/wake-pause` | `device` | `WakePause` (`paused`) | `Done` |
| `POST /v1/operator/settings/set` | `device` | `SettingSet` (`project`, `key`, `value`) | `SettingWritten` (`changed`, `previous`) |
| `POST /v1/operator/settings/reset` | `device` | `SettingReset` (`project`, `key`) | `SettingWritten` |
| `POST /v1/operator/projects/{id}/autonomy/off` | `device` | none | `Done` |
| `POST /v1/operator/projects/{id}/autonomy/wake-now` | `device` | none | `Done` |
| `POST /v1/operator/projects/{id}/reprioritize` | `device` | `request_id` (a UUID kept across retries): file the project's [reprioritize task](concepts.md#reprioritize-plans), or return the live one; see [below](#reprioritize-a-project) | `TaskView` |
| `POST /v1/operator/projects/{id}/released/off` | `device` | none: Turn off Released (the `no-releases` card); already off, nothing changes | `Done` |
| `GET /v1/operator/devices` | `owner` | | `Devices`: every paired device |
| `POST /v1/operator/devices/{id}/revoke` | `owner` | none | `Done`; only an operator token, never an agent's (404) |
| `POST /v1/operator/projects/{id}/rename` | `owner` | `Rename` (`display_name`) | `ProjectView` |
| `POST /v1/operator/projects/{id}/hidden` | `owner` | `Hidden` (`hidden`) | `ProjectView` |

A route without a body takes none (an empty body, or `{}`).

## Board and Queue

`GET /v1/operator/board` is the board in one read, placed as the web UI's board places it:
Open, Claimed, Blocked, Review, then the delivery columns (one Shipping column, or one per
delivery stage with `ui.board_delivery_layout = stages`; `stage_columns` says which), then
Done. Each column holds every card, in the board's order; `cap` is how many the web UI
shows before "Show more". Open also has `requested` (work requests awaiting approval) and
`gated` (tasks a `blocked-by` blocker holds); Done has `done` (`unseen`, `auto_unseen`) and
at most 50 cards. A card is its `task` with its state: `urgent` (urgent mail in its
thread), `blocked_by` (blocker ids), `stage` and `waiting_for` (a delivering card's own
stage), `in_pr` (a claimed task with an open PR, shown with the delivering work) and
`lease` (`left`, `ttl` seconds). A delivering card's `stage` is its stage column by its
project's enabled stages, so one that has reached none yet shows the first, with
`waiting_for`. The order is the web UI's, from the same code: attention first (urgent mail,
a plan awaiting you, blocked or in review itself or through a subtask, a lease running
out), then priority; Shipping puts what needs you first (a merge, a stuck delivery, urgent
mail), then its ship tag (ready to merge, a merge with a reason, a plain merge, then by
stage), then priority.

`GET /v1/operator/queue` is the Queue: open tasks by priority, urgent first, each group in
the order autonomy offers them, with the `reason`, whether you `ranked` it and how many
tasks wait on it (`unblocks`).

`POST /v1/operator/queue/rank` moves an open task within its priority, as a drag on the
Queue does:
- a drop: `after` and `before` are its new neighbours as your Queue shows them (absent: an
  end). A rank orders a task only among those as many others wait on, so the move lands
  there.
- "Move to…" for touch and the keyboard: `position` is `top`, `up`, `down` or `bottom`
  within its group as the Queue with `project` shows it. Already there, nothing changes.
- `clear: true` puts it back among the unranked, oldest first.

Give one of `after`/`before`, `position` or `clear` (422 otherwise). With `project`, the
neighbours come from that project's Queue, but a rank orders the priority across every
project, as the web UI's filtered Queue does. A neighbour that is no longer
an open task of that priority, or a move a concurrent one beat three times, is 409
`queue_changed`: nothing moved, read the Queue again. A task that is not open is 409
`not_open` (a backlog task ranks on the Backlog page, and a clear never touches one). The answer's `position` (from 1) and
`of` word the announcement: "now 2 of 5 in high priority".

## Dispatch a task to a selected target

`GET /v1/operator/tasks/{id}/dispatch-targets` shows only destinations that are eligible
for this task in the authenticated scope. Agent entries identify the agent; the server picks
one of its listed live sessions when dispatching. Fleet entries identify a harness and node.
The list is a snapshot: the server checks the target again when the request arrives.

`POST /v1/operator/tasks/{id}/dispatch` accepts an open or backlog task and a target, for
example:

```json
{
  "request_id": "019b0000-0000-7000-8000-000000000001",
  "target": { "type": "agent", "agent": "<agent-uuid>" }
}
```

The target is exactly one of `{ "type": "agent", "agent": "<agent-uuid>" }` or
`{ "type": "fleet", "harness": "codex", "node": "runner-1" }`. `node` may be omitted
for a harness-wide fleet queue; when supplied, the run is pinned to that node. A backlog task
and its selected destination assignment are committed in one database transaction. Session
wake delivery and fleet execution happen after that durable assignment. The normal plan and
task eligibility gates still apply. Claimed, blocked, planning, done, cancelled and other non-open states return
409. An ineligible, unavailable or stale destination returns 409 `target_ineligible`; Axle
never substitutes another agent or node.

`request_id` is a client-generated UUID. Keep it and the entire payload unchanged when
retrying. The same operator token, task, request id and target returns the same
`DispatchAccepted` acknowledgment. Reusing the id with a different task or target returns
409 `request_id_reused`. The acknowledgment means Axle accepted a wake or queued a fleet
run; it does not promise that the target will execute the task. A selected agent may defer a
wake when its session becomes busy or unavailable after the target check.

## Wake an agent about a task

`POST /v1/operator/tasks/{id}/wake` wakes one agent about the task, in any live state
(open, planning, claimed, blocked, review, delivering), without reassigning it: Axle writes
no claim, lease, status or reservation for the task. The body:

```json
{ "request_id": "019b0000-0000-7000-8000-000000000002" }
{ "request_id": "…", "target": "holder" }
{ "request_id": "…", "agent": "<agent-uuid>" }
```

- **Neither `target` nor `agent`:** the holder, when the task is held and the holder can be
  reached (idle, or busy: then the wake waits for its turn to end). Otherwise whoever is
  available: the best live, idle, eligible session in the router's order (never woken
  first, then least recently woken, most subscription headroom first), without the router's
  claim cap or subscription gate. With an offline holder the answer's `note` is
  `the holder is offline`; the holder keeps the task.
- **`"target": "holder"`:** only the holder. An offline holder gets it when it heartbeats
  again (`held_offline`, within `AXL_WAKE_HOLD_HOURS`).
- **`agent`:** that agent, which must be eligible for the task (its project, host and harness
  pins) and live.

The answer is `ForceWakeAccepted`:

```json
{ "request_id": "…", "agent": "<agent-uuid>", "holder": true, "chosen_by": "holder", "outcome": "sent" }
```

`chosen_by` is `holder`, `available` or `you` (the agent you named); `outcome` is `sent`,
`deferred` (busy: sent when its turn ends) or `held_offline`. The prompt tells the agent the
owner forced the wake and that it does not reassign the task: the holder continues or posts
what blocks it, another agent posts what it finds and does not claim, and for an open task
nobody holds, the agent may claim it as usual. The title stays framed as information.

A forced wake skips quiet hours and the wake caps, not paused wake-ups. It goes at most once
per task and agent session a minute. History records `wake_forced` ("Owner forced a wake of
…", payload `session_id`, `agent_id`, `chosen_by`, `outcome`). Its errors are 409:

| Code | When |
|---|---|
| `task_not_wakeable` | The task is done, cancelled or in the backlog. |
| `wakes_paused` | Wake-ups are paused (the kill switch). Nothing is written. |
| `no_target_available: <why>` | No holder to reach and nobody available; the rest says why, in the router's words. |
| `target_unreachable` | The holder or the named agent cannot be woken (no holder, offline with holding off, or no live session). |
| `target_ineligible` | The named agent is unknown or not eligible for the task. |
| `wake_too_recent` | The same session was force-woken about the task within the last minute. |
| `wake_in_progress` | A request with this id is still under way (reserved less than 2 minutes ago). |
| `request_id_reused` | The id was used before with another task or body. |

`request_id` works as Merge's: keep it and the body unchanged when retrying, and the same
answer comes back. Axle reserves the id before it wakes anyone; a reservation older than 2
minutes was abandoned, and a retry takes it over, without waking again if the wake already
went out. A refused request gives its id back.

## Reprioritize a project

`POST /v1/operator/projects/{id}/reprioritize` with `{"request_id": "<uuid>"}` is the project
page's **Reprioritize backlog** button: it files one plan-first, high-priority task created
by the human, whose plan an agent writes as a new order for the Queue and the Backlog, or
returns the project's live one. It is idempotent on `request_id` through the same request
ledger as dispatch: a retry answers the same task, the id reused for another project is a
409 `request_id_reused`, and a retry while the first is still under way is a 409
`reprioritize_in_progress`. With fewer than 2 open or backlog tasks it is a 409
`too_few_tasks` and nothing is filed.

## Merge a ready stack

A stack is a chain of open PRs of one repository, each based on the head branch of the one
below, holding at least one delivering task's PR. Its **ready run** is its PRs from the bottom
up that are ready: the task delivering, CI passing, GitHub's merge state `clean` (or `blocked`
by a merge queue only), not a draft, not queued, no blocking review thread, main not red.
Needs you shows one `ready-to-merge` card per stack whose ready run auto-merge won't take
(auto-merge off, in shadow or paused, a high-risk PR, a release PR). Its `merge` field, and
`GET /v1/operator/tasks/{id}/merge` for any task of the stack, is a `MergeStatusView`:

```json
{
  "state": "ready",
  "task_id": "<the bottom PR's task>",
  "fingerprint": "3f2a9c01d4e5b6a7",
  "ready": 2, "total": 4,
  "risk": "high", "approval_required": true,
  "button": "Merge 2 PRs",
  "holding": "PR #3: CI is failing",
  "reasons": [],
  "progress": null,
  "request_id": null,
  "prs": [
    { "number": 1, "repo": "acme/web", "url": "…/pull/1", "title": "…", "task_id": "…",
      "head_sha": "…", "ready": true, "state": "ready", "risk": "low", "high_paths": [],
      "in_run": true },
    { "number": 2, "ready": true, "state": "ready", "risk": "high",
      "high_paths": ["`src/store/x.rs` matches `src/store/**`"], "in_run": true, "…": "…" },
    { "number": 3, "ready": false, "state": "CI is failing", "in_run": false, "…": "…" }
  ]
}
```

`state` is `ready`, `not_ready`, `merging` (a run is under way; `progress` has `merged` and
`total`), `stopped` (`reasons` says why), `merged` (the run's PRs are all merged) or
`unavailable` (`delivery.allow_ui_merge` is off for the project, or no merge credential
covers the repository; `reasons` says which).

`POST /v1/operator/tasks/{id}/merge` with `{"request_id": "<uuid>", "fingerprint": "…",
"approve_high_risk": true}` asks Axle to merge the ready run: the PRs that were ready when
you pressed, and no others. The delivery engine merges them bottom first through
auto-merge's own path (each request pins the head), the next once GitHub retargets it and its
CI is green. A high-risk run needs `approve_high_risk: true`: the press approves those
changes. A push beyond a PR's changes at the press (the approval scope rule,
`delivery.approval_max_growth`) stops the run, and so does a removal from the merge queue or
a failed merge; the card then comes back. The answer is `MergeAccepted`
(`request_id`, `task_id`, `prs`). Its errors are 409:

| Code | When |
|---|---|
| `card_changed` | The stack is not the one `fingerprint` names (a push, a PR became ready). Nothing is sent. |
| `not_ready` | Nothing from the bottom up is ready. |
| `approval_required` | A PR of the run is high risk and `approve_high_risk` is not true. |
| `merge_unavailable` | `delivery.allow_ui_merge` is off, no merge credential covers the repository, or the delivery engine cannot track the repository. When available, `detail` explains the refusal. |
| `merge_in_progress` | A run is already under way on the stack. |
| `request_id_reused` | The id was used before with another task or body. |

`request_id` is a client-generated UUID that names one press: keep it and the body unchanged
when retrying, and the same `MergeAccepted` comes back, even after a cancel. Axle reserves the id before it writes anything, so of two requests with one id only one goes on; the other answers `merge_in_progress` (the same task and body, still under way) or `request_id_reused`. A refused request (a 409) gives its id back. `POST …/merge/approve` approves the
run's high-risk PRs for auto-merge (on) to take them, as **Approve merge** on the task page.
`POST …/merge/cancel` withdraws the run; a request GitHub already accepted is still followed.
History records each merge as `merged_from_ui` (or `queued_from_ui`), by you via the device.

## The backlog

`GET /v1/operator/backlog` answers what the Backlog page shows, every row (no page size).
Each `BacklogSection` (a project, by name) has `active` (started epics with subtasks still
parked, and tasks being planned from the backlog) and `rows` (the parked top-level items in
backlog order: ranked first, then oldest first). A `BacklogRow` holds the `task`, its `plan`
in words, `blockers` (each with `in_backlog`), `docs`, `created_by` (`you` or
`harness@host`), `epic` (`started` of `total` subtasks), `parked_by_axle`, what the actions
would do (`can_plan`; `starts`, the tasks Start moves, 0 when it does not apply; `gated`,
those waiting on a blocker still parked), `rankable`, `ranked`, the `up` and `down` places
for `POST …/rank` (absent at an end) and an epic's `children`, the parked ones first.

`POST /v1/operator/tasks/{id}/rank` is Move up, Move down and Clear rank: send `up` or
`down`'s `after` and `before` (and the page's `project` for a backlog task, so it moves in
that section), or `{"clear": true}`. It takes backlog tasks only (409 `not_in_backlog`);
an open task ranks through `POST /v1/operator/queue/rank`.

## Several backlog tasks at once

The Backlog page's **Start selected** and **Plan selected**, for a client. Read first:
`GET /v1/operator/backlog/bulk?action=start&ids=<id>,<id>` answers a `BulkPreview` and
changes nothing. Each task is `eligible`, or has a `reason`; for Start an eligible one also
has `starts` (how many tasks it moves, its parked subtasks included), `gated` (how many of
those wait on a blocker still in the backlog) and `plan_first` (it requires a plan with none
approved, so an agent plans it first). `eligible` and `skipped` count them.

Then act, as a `device`:

```http
POST /v1/operator/backlog/bulk
{"request_id": "0193f0c2-…", "action": "start", "ids": ["<epic>", "<its subtask>", "<task>"]}
```

```json
{"request_id": "0193f0c2-…", "action": "start",
 "outcomes": [{"id": "<epic>", "outcome": "started", "moved": 2},
              {"id": "<its subtask>", "outcome": "started_with", "with": "<epic>"},
              {"id": "<task>", "outcome": "skipped", "reason": "not_in_backlog"}],
 "summary": {"started": 2, "plan_requested": 0, "skipped": 1, "failed": 0}}
```

`ids` holds 1 to 50 task ids once duplicates are dropped (more, none, or an action other than
`start` or `plan` is a 422, and nothing is done). Axle runs Start or Plan this on each in
order, each in its own guarded change, so one refusal never stops the rest. Wakes follow the
usual caps, as for one task.

| `outcome` | When |
|---|---|
| `started` | Started; `moved` counts the tasks it moved, itself included. |
| `started_with` | An earlier task's Start in the same request moved it (`with`). Counted under `started`. |
| `plan_requested` | Sent to be planned. |
| `skipped` | Left alone; `reason` says why. |
| `failed` | A store error; the rest still ran. Retry those ids with a new `request_id`. |

| `reason` | When |
|---|---|
| `not_found` | No such task. |
| `not_in_backlog` | It is not in the backlog. |
| `plan_approved` | Plan: its plan is already approved (Start builds it). |
| `nothing_to_start` | Start: it sits under a task being planned only, so nothing moves. |
| `changed` | It changed while the request ran. |

`request_id` is a client-generated UUID that names one press: keep it and the body unchanged
when retrying, and the same `BulkResult` comes back, even when every task was skipped. The
same id with another action or other ids is a 409 `request_id_reused`. Axle reserves the id
before it acts: a second request with it while the first still runs is a 409
`bulk_in_progress`. A reservation that is still unsettled after 2 minutes (the server stopped
mid-loop) is taken over by the next retry, which runs the loop again: what the first run
already did reads as `not_in_backlog` (or `started_with`) the second time, so a client that
lost the first answer does not learn from the retry which tasks that run moved; their
history does (`started` or `plan_requested`, by you via the device).

## Direct chats

`GET /v1/operator/chats` is read-only and requires a device or owner operator token.
Each Axle scope has one human identity, so its paired devices see the same direct history
across agent sessions. It includes ordinary messages addressed from the human to an agent
or from an agent to the human. Project mail, agent-to-agent mail, session-addressed mail,
task threads, plans, and system messages are excluded. Reading does not change delivery,
read, or archive state.

The response is `{messages, next}`, with messages newest first. Each message has
`id`, `agent` (`id`, `project_id`, `host`, `harness`), `direction` (`to_agent` or
`from_agent`), `subject`, `body`, and `created_at`. The subject and the agent's project
ID can be null.

- `agent` selects one agent by UUID. Omit it to include all direct conversations in the
  authenticated scope.
- `limit` defaults to 50 and is clamped to 1–100.
- `before` takes the previous page's `next` and excludes that message from the new page.
  Keep the same scope and agent filter when paging. A malformed, unknown, or ineligible
  cursor returns an empty page. `next` is null when no older messages remain.

The web UI's Chat reads three more routes, over the same conversations as the classic page:

- `GET /v1/operator/chats/agents`: every agent with a live session or a recent
  conversation, the most recent conversation first. Each row has `agent` (`id`,
  `project_id`, `host`, `harness`, `state`: `working`, `waiting_on_you`, `idle` or
  `offline`, `queues`: a message sent now waits for its next step, `task`: the task it
  holds as `id`, `short_id`, `title`, and `last_seen`), `last` (`direction`, `text` as plain
  text cut to 90 characters, `at`) and `unread`, the agent's messages to you not read yet.
- `GET /v1/operator/chats/agents/{id}?before=`: `{agent, messages, older}`. Messages are
  oldest first and include the agent's task-thread posts that answer you (`answers` names
  your message). Each has `body` (markdown) and `html` (rendered as the web UI does: raw
  HTML escaped, only `http`, `https` and `mailto` links, images as links), `options` (quick
  replies; answer one with `POST /v1/operator/messages` and `reply_to`), `task`,
  `settled`, `receipt` on yours (`sent`, `delivered`, `read`) and `unread`. Pass `older`
  as `before` for the page before; an unknown agent or a malformed cursor is a 404.
  Reading changes nothing.
- `POST /v1/operator/chats/agents/{id}/read`: marks the agent's unread messages in the
  newest page (50) read, as opening the classic conversation does.

## Example

```sh
TOKEN=axl_…   # a device token
curl -s -H "Authorization: Bearer $TOKEN" https://axle.example/v1/operator/needs
curl -s -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"plan": "0193…"}' https://axle.example/v1/operator/tasks/0193…/plan/approve
```

## Events

`GET /v1/operator/events` is a server-sent event stream of the scope's public events, every
project's: the same `axle.event/1` payloads an [event sink](extensions.md#event-sinks) gets
(`{schema, id, type, occurred_at, project, data}`, see
[the HTTP API](http-api.md#public-events-axleevent1)). Ids and states only: never a title,
body, prompt, agent or session. Events are hints: on one, re-read what it names.

- Each event is a plain SSE `message` whose `id:` is its outbox sequence (a number), and
  ids never go down. On PostgreSQL a write that committed late, after a higher one was
  sent, comes with the highest id sent before it; the payload's own `id` (`evt_…`) is
  unique per event.
- **Resume.** Reconnect with `Last-Event-ID: <the last id you read>` (a browser's
  `EventSource` does this itself). The stream first sends every event after it, in order,
  then the live ones, with none repeated or skipped between the two.
- **Reset.** When the outbox no longer holds that id (it keeps
  `AXL_OUTBOX_RETENTION_DAYS`, 30 days by default) or it is not one this stream sent, the
  stream sends one `event: reset` (data `{}`, `id:` the newest event), then live events
  from there. Re-read everything you show; the ids after it are new to you.
- **Limit.** On PostgreSQL, an event that commits after a higher id you already read, while
  you were disconnected, is not replayed (the resume sends nothing twice). Events are
  hints, so the next re-read of what you show picks its change up.
- **Liveness.** Every 30 seconds the stream checks its token again and ends when it was
  revoked or lost the scope's grant; the reconnect is then a 401. A server shutting down
  ends it too. Comments (`:`) keep the connection open.

```sh
curl -sN -H "Authorization: Bearer $TOKEN" -H 'Last-Event-ID: 4182' \
  https://axle.example/v1/operator/events
```
