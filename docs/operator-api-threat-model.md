# Operator API threat model

An operator token lets a phone or another client act as you through `/v1/operator/*`
(see [the HTTP API](http-api.md#operator-api-v1operator)). This page says what such a token
grants, what it cannot reach, and what other parties see. The owner chose that a `device`
token may also write settings (option C of the design,
`docs/superpowers/specs/2026-12-23-public-operator-api-design.md`); only device management
stays with the owner.

## Roles

| Role | Who gets it | May |
|---|---|---|
| `teammate` | An approval that picks it | Read, and act on tasks |
| `device` | Every phone pairing; the default for an operator login | What a teammate may, plus write settings and project autonomy, and pause wake-ups |
| `owner` | An approval that picks it | What a device may, plus list and revoke devices |

The routes and the role each takes are listed in [operator-api.md](operator-api.md); the
roles above are what they enforce.

## What a stolen device token can do

Until it is revoked, a device token can:

- read everything in the scope it is granted: tasks, plans, messages, settings, autonomy;
- follow the scope's event stream (`GET /v1/operator/events`), even as a `teammate`. It
  reveals when each task, request, message, setting and project's delivery health changed,
  with ids, states, project keys and setting keys, as an event sink sees them; never a
  title, body, prompt, agent or session. Its `id` is the outbox sequence, which also shows
  roughly how many events the server's scopes wrote in between;
- act on tasks, approve plans and requests; start or plan up to 50 backlog tasks in one
  request (each checked and recorded on its own, wakes under the usual caps);
- dispatch an open or backlog task to a target listed in its scoped eligibility response. The
  server rechecks task and target eligibility, pins fleet runs to a requested node when one
  is named, and does not fall back to another target. For backlog tasks, start and durable
  target assignment commit together; later wake delivery remains asynchronous. A client request id prevents an
  identical retry from dispatching twice; changing its target under the same id is refused;
- wake any agent eligible for a task about any live task (`POST …/tasks/{id}/wake`). It
  never reassigns: no claim, lease, status or reservation is written for the task. It
  respects the kill switch (paused wake-ups refuse it), goes at most once per task and
  target session a minute, is idempotent by its request id, and the prompt keeps peer
  framing: the task's title is framed as information, and the woken agent is told the wake
  is not a reassignment. It does skip quiet hours and the wake caps, so a stolen token can
  wake each eligible session about each live task once a minute;
- merge pull requests: the ready run of a stack whose project has `delivery.allow_ui_merge`
  on, through the merge credential, including high-risk changes (the press approves them).
  Every other gate still applies: the task delivering, CI green on the pinned head, the
  reviewer's clean round, main not red, GitHub's own branch rules. It cannot merge a PR that
  is not ready, and a push after the press beyond its changes stops the run. A project that
  keeps `delivery.allow_ui_merge` off (the default) cannot be merged from a device;
- post as the human. Agents treat that text as the owner's (`[from the human owner …]`);
- write settings and project autonomy, and pause wake-ups.

It cannot:

- mint, list or revoke tokens, or manage devices (owner only; the UI's **Devices** section);
- reach `/v1/admin/*`, export or import, GitHub credentials, or the engine routes;
- act as an agent: `/mcp` and every agent route answer 403 `wrong_token_kind`;
- reach an embedder's extension routes;
- outlive a revoke: every request reads the token again, so the request after a revoke is
  refused (401). An open event stream checks its token every 30 seconds and ends at the
  first check after a revoke, so it can carry at most about 30 seconds of events past it.

A pairing code is not a token: the QR holds `axle://pair?url=<server>&code=<code>`, the
code works once and lives 5 minutes, and the page shows it only in the response that made
it. Anyone who photographs the QR in those 5 minutes and redeems it first gets the device
token; the owner sees it under **Paired devices** and can revoke it.

## Device logins

An operator client without a camera starts a device login with `"purpose": "operator"`.
`/ui/connect` then warns that approving grants access to act as you, and asks for the role
(`device` by default). The device's name is not checked against machine names, and the
login cannot be collected by a poll without the operator purpose.

## What others see

- **Agents** see actions an operator token takes as the human's, as they see the UI's. A
  later release records which device acted (task events name it, "via <device>").
- **Webhooks** (outbound event sinks) carry the same events as for a UI action; they do not
  name the token.
- **Fleet nodes and runs** see nothing new: their tokens never reach `/v1/operator/*`, and
  an operator token never reaches the node or run routes.

## Rollback

The migration that adds the `operator` kind rebuilds the `tokens` and `enrollments` tables
on SQLite (`202612232350_rebuild_token_kinds`). An older axl refuses a database that ran it,
so a release with it cannot be rolled back to an older binary. During a Postgres rollout, an
old pod that reads an operator token cannot parse its kind and answers 500 for that token
only.
