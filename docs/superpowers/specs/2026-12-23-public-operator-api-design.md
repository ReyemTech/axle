# Public operator API (design)

Status: approved (option C), task `axl-05e86aeb`. Built in three PRs; PR 1 is
`axl-31f50f57`.

## Goal

Let a phone app or another client act as the human owner over a stable HTTP API, without a
browser session and without becoming an agent. Pairing is a QR scan on the Tokens page; a
headless client uses the device login. The owner can see every paired device and revoke it.

## Decision: a new token kind (option C)

Operator tokens are a fourth `tokens.kind`, `operator`, beside `agent`, `node` and `run`,
with a `role`: `owner`, `device` or `teammate`. The owner chose option C: option A (a new
kind, a route table describing the API) where a `device` token may also write settings and
project autonomy. Only device management (listing and revoking devices) is owner-only.

Rejected: reusing agent tokens (an agent would gain the human's powers, and the human's
voice could be forged by any agent machine); UI session cookies for the app (CSRF, no
revocation per device, cookie lifetime).

## Facts this builds on

- Bearer auth (`require_token`) is one uncached read per request (`check_token_scopes`), so
  a revoke refuses the next request. `fleet::admit(kind, path)` decides which kind reaches
  which path.
- Machine lists filter `kind = 'agent'`, so a new kind stays out of them.
- `tokens` is server-level (no `scope_id`); `token_grants` says where a token acts;
  `enrollments` is scoped with row-level security.
- Enrollment already branches on `purpose` (`agent`, `node`); a token is minted inside the
  transaction that consumes its enrollment.
- Every UI POST runs under `AutonomyService::begin_change` and republishes the autonomy
  snapshot before answering.

## PR 1: tokens, pairing and the device list (`axl-31f50f57`)

**Schema.** Two migrations, the same names in both backends:

- `202612232350_rebuild_token_kinds`: widens `tokens.kind` and `enrollments.purpose` with
  `operator`. Postgres swaps the two CHECK constraints in place; SQLite rebuilds both tables
  as pure copies (every column in order, the UNIQUE columns, `enrollments_status_expiry`,
  both enrollment scope triggers) outside sqlx's transaction with foreign keys off, then runs
  `PRAGMA foreign_key_check`. Both files carry `-- axl:rebuild`, so an older axl refuses the
  database.
- `202612232351_operator_tokens`: nullable `tokens.role` and `enrollments.role`, plain text
  without CHECK. No rows written.

**Domain.** `TokenKind::Operator`, `EnrollmentPurpose::Operator`, `OperatorRole { Teammate,
Device, Owner }` (ordered least first).

**Auth.** `check_token_scopes` / `verify_scoped` return `VerifiedToken { id, label, scopes,
kind, role }`, still one read. `require_token` adds an `Operator { token, role, label }`
extension for an operator token. `fleet::admit`: an operator token reaches only
`/v1/operator/*` and `/v1/token/revoke`; agent, node and run tokens never reach
`/v1/operator/*`; `/mcp` refuses operator tokens. Extension routes (`embed::auth`) refuse
them for now.

**Operator routes** (`src/http/operator/`). `require_operator` is a per-route layer naming
the least role; below it is 403 `insufficient_role`. Bearer only, no CSRF, no cookies. PR 1
ships `GET /v1/operator/me`. The UI's change-and-publish wrapper becomes
`AutonomyService::changing(fut)`, shared with the PR 2 writes.

**Enrollment.**

- Pairing code: `issue_code_for(label, Operator)`, 5-minute TTL, redeemed with
  `POST /v1/enroll {code, host: <device name>, purpose: "operator"}`. It always mints a
  `device` token. No machine-name clash check (as for nodes).
- Device login: `POST /v1/login/start {host, purpose: "operator"}`, poll with the same
  purpose. `/ui/connect` says the approval grants access to act as you and asks for the role
  (default `device`); the approval stores it in `enrollments.role`, and the consuming
  transaction sets `tokens.kind = 'operator'` and copies the role.

**UI** (`/ui/tokens`, new **Devices** section).

- **Pair a phone**: a label form; the POST response shows the QR, the code and the pairing
  link once (`Cache-Control: no-store`). The QR holds `axle://pair?url=<public url>&code=<code>`,
  never a token. It is drawn server-side as inline SVG with the `qrcode` crate (SVG only, no
  default features; MIT OR Apache-2.0, passes `cargo deny`). The fallback, a vendored pinned JS
  encoder, was not needed.
- **Paired devices**: every live operator token (label, role, created, last used), revoked
  through the existing `/ui/tokens/{id}/revoke`.

**Docs.** This design, the plan, `docs/operator-api-threat-model.md`, `docs/web-ui.md`
(Devices, the operator login) and `docs/http-api.md` (the enroll and login `purpose`, the
token kind, `/v1/operator/me`).

## PR 2: the operator routes

36 routes under `/v1/operator` (`axl-0ce4e5d9`; listed in `docs/operator-api.md`), each with
its least role, as the owner approved:

- `teammate`: reads only: who it is, projects, tasks across projects with filters, a task
  with its plan, history and thread, Needs you, the inbox, settings, autonomy, usage, stats.
- `device`: everything a teammate may, plus act as the human: create, post, approve plans
  and ask for changes, approve, decline and answer requests, start, plan this, backlog,
  priority, cancel, ack; send and archive mail, hide and unhide Needs you cards, pause
  wake-ups, and (option C) write and reset settings and turn project autonomy off or wake it.
- `owner`: list and revoke devices, rename and hide projects.

One route table (`http::operator::table`) mounts the router and writes the OpenAPI document,
so the two cannot drift. Shared rules moved out of the UI handlers into services: the plan
choice (`TaskService::approve_plan_choosing`), create validation
(`TaskService::create_as_human`), request reply and wake (`MessageService::reply_to_request`),
the wake pause (`MessageService::set_wake_paused`) and the settings write
(`settings::write`). The Needs you builder stays in `ui::needs` (it renders as it builds);
the API reads it through `ui::needs::shown` and hides through `ui::actions::hide_card`.
`HUMAN_VIA` is read at the three insert points (`task_events`, `messages`, `tasks`) of both
backends, only for an `Actor::Human` write without a token of its own. The `token_id`
readers were checked: the archive export (it carries the referenced operator token), and
nothing that takes a non-NULL `token_id` to mean an agent.

Also: request and response DTOs; the UI handlers' logic moves into services so the UI and
the operator API call the same code; a `HUMAN_VIA` task-local fills `token_id` on the
events, messages and tasks the human writes (NULL today), and the timeline shows
"via <device>"; every write runs under `AutonomyService::changing`; a route-table OpenAPI
document at `GET /v1/openapi.json` with schemas from `schemars`; `docs/operator-api.md`.
Before it, check every reader of `token_id` on those tables (a human action gains one).

## PR 3: the event stream

`GET /v1/operator/events`: server-sent events with `id` = the outbox sequence. A reconnect
with `Last-Event-ID` replays from `relay_outbox_since`; an id older than the outbox keeps
answers one `reset` event (re-read everything). Every 30 seconds the stream re-checks that
the token is still live and ends when it is not.

## Threat model

See `docs/operator-api-threat-model.md`. In short, under option C a stolen device token can
read everything in its scope, act on tasks, approve plans and requests, post as the human
(agents treat that as owner text), write settings and project autonomy, and pause wake-ups.
It cannot mint or revoke tokens or manage devices, reach admin, export or import, GitHub
credentials or the engine routes, or act as an agent. It ends at revoke.

## Risks

- After the rebuild an older axl refuses the database: no binary rollback. Said in the PR
  body and the release notes.
- Mid-rollout on Postgres an old pod cannot parse an operator token's kind and answers 500
  for that token only.
- PR 2 gives human actions a `token_id`; readers that take a non-NULL `token_id` to mean an
  agent must be checked first.

## Acceptance (PR 1)

1. `operator-token-confined`: `http_operator::token_kinds_reach_their_own_routes`.
2. `qr-pairing-one-device-token`: `tokens::pair_a_phone_mints_one_device_token`.
3. `revoke-is-immediate`: `store_tokens::revoked_operator_token_is_refused` (both backends).
4. `token-rebuild-keeps-rows`: `migrations::token_kinds_rebuild_keeps_every_row`.
