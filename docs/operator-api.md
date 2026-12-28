# Operator API

`/v1/operator` is Axle's stable HTTP API for acting as you: a phone app, a script or another
client does what the web UI does, without a browser session and without being an agent. The
rest of `/v1` is internal to the bridge and the hooks and may change between releases.

The machine-readable description is `GET /v1/openapi.json` (OpenAPI 3.0, no token needed).
It and the router are built from one route table, so every route below is in it with its
query parameters, its JSON body, its answer and its least role (`x-axl-min-role`).

## Tokens and roles

Only an operator token reaches these routes, sent as `Authorization: Bearer axl_…`. A
browser's UI session cookie is ignored, so there is no CSRF check. Get one by pairing a phone
on the Tokens page (**Devices**, a `device` token) or with the device login
(`POST /v1/login/start` with `"purpose": "operator"`, approved on `/ui/connect`, which picks
the role); see [the HTTP API](http-api.md#post-v1enroll). Revoking the token on the Tokens
page (or `POST /v1/token/revoke` with it) refuses the next request.

Each route takes a least role. A token below it gets 403 `{"error":"insufficient_role"}`.

| Role | May |
|---|---|
| `teammate` | Read: who it is, projects, tasks, a task with its plan, history and thread, Needs you, your inbox, settings, autonomy, usage, stats, whether wake-ups are paused. |
| `device` | Everything a teammate may, plus read direct agent chats and act as you: create tasks, post, approve plans and ask for changes, approve, decline and answer work requests, start, plan, park, reprioritise, cancel and ack tasks, send and archive mail, snooze and restore Needs you cards, pause wake-ups, write and reset settings, turn a project's autonomy off or wake its waiting tasks. |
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
| 409 | The state does not allow it, or what you read changed: `plan_changed` (a newer plan was submitted), `request_changed` (the request moved past the version you read), `card_changed` (the Needs you card is not the situation you saw). Nothing was done. |
| 422 | A value the action cannot use (an empty title, an unknown priority, a setting value the key refuses). |

Stale guards are not optional: a plan decision names the plan you read (`plan`), a request
decision or reply the task version you read (`version`), a snooze the card's `fingerprint`.

## Routes

Ids are UUIDs; `{id}` of a project also takes its key (`github.com/acme/web-app`). Times are
RFC 3339.

| Route | Least role | Body | Answer |
|---|---|---|---|
| `GET /v1/operator/me` | `teammate` | | `Me`: token id, label, role, scope |
| `GET /v1/operator/projects` | `teammate` | | `Projects` |
| `GET /v1/operator/tasks` | `teammate` | query `project`, `status`, `priority`, `title`, `after`, `limit` | `Tasks`, with `next` for the next page |
| `GET /v1/operator/tasks/{id}` | `teammate` | | `TaskDetail`: the task, its latest plan, its last 100 events, its thread |
| `GET /v1/operator/needs` | `teammate` | | `Needs`: the cards Needs you shows now |
| `GET /v1/operator/inbox` | `teammate` | query `project`, `limit` | `Inbox`: your unarchived mail |
| `GET /v1/operator/settings` | `teammate` | query `project` (a key) | As [`GET /v1/settings`](http-api.md#get-v1settings) |
| `GET /v1/operator/autonomy` | `teammate` | query `project` (a key) | As [`GET /v1/autonomy`](http-api.md#get-v1autonomy) |
| `GET /v1/operator/usage` | `teammate` | query `days` (default 7) | `Usage`: the total and by project |
| `GET /v1/operator/stats` | `teammate` | | `Stats`: tasks by status, unread mail |
| `GET /v1/operator/wake-pause` | `teammate` | | `WakePauseState` (`paused`): whether wake-ups are paused, for every project in the scope |
| `GET /v1/operator/events` | `teammate` | header `Last-Event-ID` | `text/event-stream` of `PublicEvent`; see [Events](#events) |
| `GET /v1/operator/chats` | `device` | query `agent`, `before`, `limit` | `Chats`: direct human–agent messages with a `next` cursor |
| `POST /v1/operator/tasks` | `device` | `CreateTask` | `TaskView` |
| `POST /v1/operator/tasks/{id}/post` | `device` | `Post` | `MessageView` |
| `POST /v1/operator/tasks/{id}/answer` | `device` | `HumanQuestionAnswer` (`revision`, `answer`, optional `note`) | `TaskView`; adds a task-thread message and resumes its owner, 409 if stale |
| `POST /v1/operator/tasks/{id}/plan/approve` | `device` | `PlanApprove` (`plan`, `option`, `note`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/plan/changes` | `device` | `PlanChanges` (`plan`, `note`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/request/approve` | `device` | `RequestDecision` (`version`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/request/decline` | `device` | `RequestDecision` (`version`, `note`) | `TaskView` |
| `POST /v1/operator/tasks/{id}/request/reply` | `device` | `RequestReply` (`version`, `body`); wakes the requester | `MessageView` |
| `POST /v1/operator/tasks/{id}/start` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/plan-this` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/backlog` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/priority` | `device` | `SetPriority` | `TaskView` |
| `POST /v1/operator/tasks/{id}/cancel` | `device` | none | `TaskView` |
| `POST /v1/operator/tasks/{id}/ack` | `device` | none | `TaskView` |
| `POST /v1/operator/messages` | `device` | `SendMessage` (`to`: `project:<id>`, `agent:<id>` or `task:<id>`) | `MessageView` |
| `POST /v1/operator/inbox/{id}/archive` | `device` | none | `Done` |
| `POST /v1/operator/needs/hide` | `device` | `NeedsHide` (`key`, `fingerprint`, `for`: `1h`, `4h`, `tomorrow`, `1w` or `dismiss`) | `Done` |
| `POST /v1/operator/needs/unhide` | `device` | `NeedsUnhide` (`key`) | `Done` |
| `POST /v1/operator/wake-pause` | `device` | `WakePause` (`paused`) | `Done` |
| `POST /v1/operator/settings/set` | `device` | `SettingSet` (`project`, `key`, `value`) | `SettingWritten` (`changed`, `previous`) |
| `POST /v1/operator/settings/reset` | `device` | `SettingReset` (`project`, `key`) | `SettingWritten` |
| `POST /v1/operator/projects/{id}/autonomy/off` | `device` | none | `Done` |
| `POST /v1/operator/projects/{id}/autonomy/wake-now` | `device` | none | `Done` |
| `GET /v1/operator/devices` | `owner` | | `Devices`: every paired device |
| `POST /v1/operator/devices/{id}/revoke` | `owner` | none | `Done`; only an operator token, never an agent's (404) |
| `POST /v1/operator/projects/{id}/rename` | `owner` | `Rename` (`display_name`) | `ProjectView` |
| `POST /v1/operator/projects/{id}/hidden` | `owner` | `Hidden` (`hidden`) | `ProjectView` |

A route without a body takes none (an empty body, or `{}`).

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
