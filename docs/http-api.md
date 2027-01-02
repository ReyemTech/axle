# HTTP API

Axle's HTTP surface: health probes, the MCP endpoint, and a `/v1` JSON API. **`/v1/operator`
is stable**: the [operator API](operator-api.md), for clients that act as you, described by
`GET /v1/openapi.json`. The rest of `/v1` exists for the bridge and the hooks: treat it as
internal, it may change between releases.

| Path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | none | Liveness |
| `GET /readyz` | none | Readiness (the database answers) |
| `POST /mcp` (and `GET`, `DELETE`) | bearer token | MCP over Streamable HTTP |
| `POST /v1/register` | bearer token | Register a session |
| `POST /v1/heartbeat` | bearer token | Presence and lease renewal |
| `POST /v1/turn` | bearer token | A hook's turn report (busy or idle) |
| `POST /v1/activity` | bearer token | A hook event: a heartbeat that renews leases, and what it says about subagents |
| `POST /v1/wake/result` | bearer token | A bridge's report of what its adapter did with a wake |
| `POST /v1/wake/validate` | bearer token | Whether a held autonomy wake still stands, renewing its reservation |
| `POST /v1/receiver` | bearer token | Claim or renew a session's receiver lease (for `axl watch`) |
| `DELETE /v1/receiver` | bearer token | Give a session's receiver lease up (`axl watch` exiting) |
| `POST /v1/receiver/pending` | bearer token | Whether mail missed in a stream gap would wake the session (`axl watch`) |
| `POST /v1/wake/pending` | bearer token | The same answer for a bridge after an in-place switch, a reconnect or a `Lagged` event, without a receiver lease |
| `GET /v1/session` | bearer token | One session's wake channel and turn state, for `axl status` |
| `GET /v1/review-local` | bearer token | The session's local review gate, as `whoami`'s `review_local` (`allowed`, `reason`, `reviewer`), for `axl check`'s `ask` rules |
| `GET /v1/events` | bearer token | Server-sent events for one session |
| `GET /v1/inbox/summary` | bearer token | Unread mail, for hooks |
| `GET /v1/leases` | bearer token | Tasks the session holds, for hooks |
| `GET /v1/tasks` | bearer token | Filtered, paginated task list |
| `GET /v1/tasks/{id}/timeline` | bearer token | A task's timeline spans, with its subtasks', paged |
| `GET /v1/conversations/{agent}` | bearer token | The session's agent's chat with the human |
| `GET /v1/tasks/recommended` | bearer token | The tasks the session's agent could claim, in fit order |
| `GET /v1/profile`, `PUT /v1/profile` | bearer token | The session's agent's declared capability profile |
| `GET /v1/metrics` | bearer token | Process metrics for the selected project and period |
| `GET /v1/project` | bearer token | The session's project and any git remote waiting, for hooks |
| `GET /v1/context` | bearer token | The session's [agent instructions](concepts.md#agent-context) with an ETag, for hooks |
| `POST /v1/reservations/check` | bearer token | Which other live tasks reserve the staged files, for the git guard (read-only) |
| `POST /v1/push-intent` | bearer token | A short-lived, session-bound intent from the installed git pre-push guard |
| `GET /v1/worktree/evidence` | bearer token | The named tasks' status, lease, workspace and PRs, for `axl worktree cleanup` (read-only) |
| `POST /v1/usage` | bearer token | Report token usage for a session the token owns |
| `POST /v1/limits` | bearer token | Report a harness's rate-limit windows for a session the token owns |
| `POST /v1/models` | bearer token | Report the models a session's harness can run (`work.planning_model`'s "best") |
| `POST /v1/delivery/report` | bearer token | A released or deployed signal (`axl report`) |
| `POST /v1/review-jobs/claim` | agent token | Lease the oldest [review job](#local-reviewer-v1review-jobs) this token may run |
| `POST /v1/review-jobs/{id}/release` | agent token | Hand a held review job back to the queue |
| `POST /v1/review-jobs/{id}/renew` | agent token | Extend a held review job's lease |
| `POST /v1/review-jobs/{id}/receipt` | agent token | Post a review job's findings |
| `POST /hooks/delivery/{hook_id}` | HMAC signature | A project's signed delivery webhook |
| `POST /hooks/task/{hook_id}` | HMAC signature | An event for the project's `work.triggers` ([task hook](delivery.md#task-hook)) |
| `POST /v1/forge/{forge}/webhook` | forge signature | A forge event for the delivery engine (`github` only) |
| `GET /v1/forge/{forge}/install/callback` | signed `state` | Where the forge sends the browser after an App install |
| `GET /install.sh` | none | The shell installer, with this server's address baked in |
| `POST /v1/enroll` | none, per-IP limit | Redeem a one-time code for a token |
| `POST /v1/login/start` | none, per-IP limit | Begin a device login |
| `POST /v1/login/poll` | none, per-IP limit | Collect the token once the login is approved |
| `GET /v1/whoami` | bearer token | The token's label and the server version |
| `GET /v1/scopes` | bearer token | The scopes the token is granted |
| `GET /v1/settings` | bearer token | The effective settings, for the owner or one project (read-only) |
| `GET /v1/autonomy` | bearer token | What autonomy does per project and why not: mode, holds, limits, budget (read-only) |
| `POST /v1/token/revoke` | bearer token | Revoke the calling token |
| `/v1/operator/*` | operator token | The [operator API](operator-api.md): act as you (stable) |
| `GET /v1/openapi.json` | none | The operator API's OpenAPI 3.0 document |
| `/ui/…` | UI sign-in | The [web UI](web-ui.md) (HTML, not an API) |

## Authentication

Every `/mcp` and `/v1` request needs `Authorization: Bearer <token>`, with a token from
`axl token create`. The scheme name is case-insensitive.

| Status | Body | When |
|---|---|---|
| 401 | `{"error":"unauthorized"}` | Missing, unknown or revoked token. |
| 429 | `{"error":"rate_limited"}` plus `Retry-After: <seconds>` | The token is over `AXL_RATE_LIMIT_PER_SEC` / `AXL_RATE_LIMIT_BURST`. Opening an event stream counts as one request. |
| 500 | `{"error":"internal error"}` | Details go to the server log only. |

A session can only be used with the token that registered it. Another token gets 403
`session <id> was registered with a different token`.

**Token kinds.** A token is an `agent` token (`axl token create`, `axl login`), a `node`
token (a [fleet](#fleets-v1fleet) node's, from a node code), a `run` token (one fleet run's,
minted by its claim and expiring at the run's deadline plus 15 minutes) or an `operator`
token (a paired phone's or another client's that acts as you, see
[the operator API](#operator-api-v1operator)). An agent token may call everything but
`/v1/fleet/*` and `/v1/operator/*`; a node token only the node routes (`/v1/fleet/stream`,
`/heartbeat`, `/claim`); a run token what an agent token may, plus its own run's
`/v1/fleet/runs/{id}/*`; an operator token only `/v1/operator/*` and `/v1/token/revoke`
(never `/mcp`, nor an extension's routes). Any other use is 403
`{"error":"wrong_token_kind"}`. An expired token is refused like a revoked one (401). The
Tokens page and `axl token list` list agent tokens only as machine tokens; the Tokens page
lists operator tokens under **Devices**.

### Scopes

A token is granted a set of scopes. A request names the one it runs in with
`X-Axl-Scope: <name>` (a scope's id works too), and the server accepts it only when the
token grants that scope. A token with a single grant needs no header. The check runs on
every `/mcp` and `/v1` request, after the token check:

| Status | Body | When |
|---|---|---|
| 403 | `{"error":"scope_not_granted","detail":"this token is not granted scope \"x\"; it is granted: default"}` | `X-Axl-Scope` names a scope the token is not granted. |
| 403 | `{"error":"scope_required","detail":"…"}` | No header, and the token is granted several scopes. |
| 403 | `{"error":"scope_not_served","detail":"this server does not serve that scope"}` | The request's scope is granted, but this server (an embedder bound to one scope) serves another. |

A token is granted the scope it was created in (every token from before scopes is granted
the server's `default`); `axl token grant` adds more. With one grant, requests without the
header, and requests that name `default`, behave exactly as before. The bridge, the hooks,
usage reports and `axl` commands send the header when a scope is chosen ([`axl scope`](cli.md#axl-scope)).

`GET /v1/scopes` returns the scopes the calling token is granted, as
`{"scopes": [{"id": "01a2…", "name": "default"}]}` (the id is the scope's UUID). `axl scope list` reads it.

## Health probes

```sh
curl -s http://127.0.0.1:7420/healthz   # ok
curl -s http://127.0.0.1:7420/readyz    # ok, or 503 "store unavailable"
```

`/healthz` answers whenever the process is up. `/readyz` also runs a trivial database query.
The Helm chart wires both into the pod's probes.

`axl serve` opens its port before the database: while it migrates and starts, `/healthz`
answers 200 `ok`, and `/readyz` and every other route answer 503 `starting`. A liveness probe
therefore does not kill a long migration ([probes and long
migrations](deploy/kubernetes.md#probes-and-long-migrations)). A script that starts a server
and then uses it, or its database, waits on `/readyz`, not `/healthz`.

## Versions

Every response, the probes included, carries two headers:

| Header | Meaning |
|---|---|
| `X-Axl-Server-Version` | The server's version, such as `0.1.3`. |
| `X-Axl-Min-Client` | The oldest client version the server accepts. It changes only with a release that breaks the protocol. |

```sh
curl -sI http://127.0.0.1:7420/healthz | grep -i x-axl
```

`axl` (the CLI, the bridge and the hooks) sends `X-Axl-Client-Version: <its version>` on every
request. When that version is below `X-Axl-Min-Client`, every `/v1` route (the unauthenticated
enroll, login and admin routes too) and `/mcp` answer before the token check with:

| Status | Body |
|---|---|
| 426 | `{"error":"client_too_old","detail":"… run axl upgrade","server_version":"…","min_client":"…"}` |

A request without the header, or with one that is not a `major.minor.patch` version, is never
refused for its version, so scripts and other clients keep working.

## `/mcp`

The same 18 [MCP tools](mcp-tools.md) the bridge serves, over the MCP Streamable HTTP
transport. Requests are limited to 1 MB. Use this for MCP clients that can send headers and
cannot spawn a local process.

### Identity headers

A direct client identifies itself with headers. None is required.

| Header | Default | Meaning |
|---|---|---|
| `X-Axl-Harness` | `unknown` | The harness name, such as `claude-code`. |
| `X-Axl-Host` | `unknown` | The machine name. |
| `X-Axl-Project` | none | The home project key. |
| `X-Axl-Session` | derived | A session id (a UUID; other text is hashed into one). |
| `X-Axl-Cwd` | none | The session's folder (percent-encoded). Recorded as the [workspace](mcp-tools.md#task_update) of the tasks the session holds on `task_claim`, `task_post` and `task_complete`. |
| `X-Axl-Worktree` | none | The git worktree root around that folder (percent-encoded); recorded in its place when sent. |
| `X-Axl-Branch` | none | The checked-out git branch (percent-encoded). |
| `X-Axl-Client-Version` | none | The client's version; below the server's minimum, the request gets 426 (see [Versions](#versions)). |

`/mcp` is stateless: `initialize` returns no `Mcp-Session-Id`, any request is served without
an earlier `initialize`, and `GET` and `DELETE` answer 405. Without `X-Axl-Session`, the
session is derived from the token and the other headers, so the client keeps one session
per agent and token (two such clients with the same headers share it; send
`X-Axl-Session` to keep them apart). A client that still sends an `Mcp-Session-Id` from an
older server keeps the session derived from it. Direct clients get presence from their tool calls but no
hooks.

## Moving data: `/v1/admin/*`

The routes `axl move`, `axl db backup` and `axl host rename` use ([moving to another
server](cli.md#moving-to-another-server)).
They never accept an agent token (403 `owner required: an agent token cannot export or
import…`). A request is the owner's when it carries `X-Axl-Admin-Secret: <AXL_ADMIN_SECRET>`
(only when the secret is set) or `Authorization: Bearer axlo_…`, an owner grant. Responses
are `Cache-Control: no-store`.

| Route | What it does |
|---|---|
| `POST /v1/admin/grant/start` `{"host","purpose"}` | No auth, per-IP limited like enrollment. `purpose` is `move` (the default), `host-rename`, `backup` or `github`; a `host-rename` grant opens only `/v1/admin/host/rename`, a `backup` grant only `/v1/admin/backup`, a `github` grant only `/v1/admin/github*`. Returns `device_code`, `user_code`, `verify_url` (`/ui/move-grant`), `interval`, `expires_in` (600). |
| `POST /v1/admin/grant/poll` `{"device_code"}` | `{"grant":"axlo_…"}` once the owner approved at `verify_url` (handed out once, valid one hour); otherwise 400 `authorization_pending`, `denied` or `expired`. |
| `GET /v1/admin/info` | `axle_version`, `format_version`, `backend`, `migrations`, `counts` per table, `empty`, `blocking` (the tables that make it not empty), and `import_modes` (`["fresh","merge"]`; a server without it cannot merge). |
| `GET /v1/admin/export` | The whole server as `application/x-ndjson`, streamed from one snapshot. |
| `GET /v1/admin/backup` | SQLite only: a consistent copy of the database file (`VACUUM INTO` a private temp directory next to it, owner-only, removed when the download ends or the client goes away), as `application/vnd.sqlite3` with `Content-Length`, `X-Axl-Backup-Sha256` (hex) and `X-Axl-Schema-Version` (the highest migration). Per-IP limited like enrollment; one backup at a time (409 `backup_running`); 501 `unsupported` on PostgreSQL (use `pg_dump`). Accepts a `backup` or `move` grant, or the admin secret. `axl db backup` uses it. |
| `POST /v1/admin/host/rename` `{"token","host","reclaim"}` | Renames the machine whose agent token is `token` to `host` ([machine names](cli.md#machine-names)): 200 `{"host","agents","shared","local_projects","released","released_to"}`; 409 `host_taken` (another machine uses the name). With `"reclaim":true` (`axl host rename --reclaim`), a reservation left by another machine's rename is released first (`released` agents, which led to `released_to`); a name another machine actively uses is still 409, and 409 `reclaim_refused` (nothing changed) when the renamed machine would lose its route to a local project; 404 for a token that is not live; 400 `invalid_host`. Accepts a `host-rename` or `move` grant, or the admin secret. |
| `POST /v1/admin/import` | Loads an export into an empty server in one transaction: 200 `{"mode":"fresh","imported":{table: n},"manifest_counts":{table: n},"verified":"before_commit"}` (the counts are checked in the transaction, before it commits); 409 `not_empty`, `version_mismatch` or `conflict` (a row clashes on a key; the table and key are named); 400 `invalid_archive` (malformed or truncated). On any error nothing is written. |
| `POST /v1/admin/import?merge=true[&dry_run=true]` | Merges an export into a server that may hold data ([merging](cli.md#merging-into-a-server-that-has-data)), in one transaction; `dry_run=true` runs it and rolls it back. 200 `{"mode":"merge","dry_run","imported","matched","added","manifest_counts","verified":"before_commit","message_seq_offset","setting_seq_offset","notes":[{"table","key","action","detail"}],"notes_truncated"}`: `imported[t] + matched[t]` is the archive's count for each table, `added` the history rows the merge wrote, `action` is `matched`, `kept_target` or `took_source`. 400 for `dry_run` without `merge` or an unknown parameter; otherwise the same errors as above, minus `not_empty`. |
| `PUT /v1/admin/findings/embeddings/{openai\|bedrock}/key` | Owner (admin secret or a `move` grant). Seals and stores the [knowledge embeddings](configuration.md#knowledge-embeddings) key (the route keeps its old path): `{"api_key"}` for `openai`, `{"access_key_id","secret_access_key"}` for `bedrock`. 200 `{"stored":true,"provider"}`; 409 without `AXL_SECRET_KEY`. The key is never answered. `DELETE` revokes it: `{"revoked":bool,"provider"}`. |

The archive is newline-delimited JSON: a `manifest` line (format version, Axle version,
migration versions, record counts, `created_at`, the source's highest outbox seq,
`token_hashes_included` and the tables left out), one `row` line per record
(`{"type":"row","table":"tasks","row":{…}}`) in dependency order, and an `end` line with
the row total. See `docs/superpowers/specs/2026-11-29-move-design.md` for the format.

## GitHub credentials: `/v1/admin/github*`

The routes `axl github` uses ([`axl github`](cli.md#axl-github)). Owner auth as above: a
`github` or `move` grant, or the admin secret; an agent token gets 403. They act on the
server's one scope. No answer holds a token, private key, webhook secret or sealed value.
Errors are `{"error": class, "detail": text}`.

| Route | What it does |
|---|---|
| `GET /v1/admin/github` | `host`, `api_url`, `web_url`, `webhook_url` (`AXL_GITHUB_WEBHOOK_URL`, else `AXL_PUBLIC_URL` + `/v1/forge/github/webhook`, or null), `public_url` (`AXL_PUBLIC_URL` or null), `webhook_url_override` (whether `webhook_url` is `AXL_GITHUB_WEBHOOK_URL`), `secret_key` (bool), `source_on` (whether the GitHub source started on), `app` (`{"app_id","from":"env"\|"stored"}` or null), `binding` (`auto` or `signed_state`), `app_error`. Calls no GitHub API. |
| `GET /v1/admin/github/status` | `{"info", "credentials", "installations", "repos"}`. Each repo: `read` and `write` (`source` label, `credential` in words, `missing` permissions or null when unknown, `error`, `unverified`: permissions the check could not confirm, never counted as granted: a merge token's writes, or a read that answered 404 or 422 on a visible repository), `rate_limit` (`limit`, `remaining`, `reset_at`) or `rate_limit_error`, `webhook` (`healthy`, `summary`, `last_ok_at`, `last_event`, `last_failure_at`, `last_failure_reason`, `counts` by outcome over the last day, from the reading installation's and the repo's project webhooks' deliveries; null: none, not set up), `last_observed_at`. Reads the App's installations first (at most 15 s) and each read credential's rate limit once. |
| `GET /v1/admin/github/credentials` | `{"credentials": [{"id","kind","purpose","last4","account","status","status_reason","expires_at","last_used_at","created_by","created_at"}]}`. |
| `POST /v1/admin/github/tokens` `{"purpose":"read"\|"merge","token","dry_run"}` | Checks the token (`GET /user`, then every project repository) and stores it sealed: `{"check":{"login","expires_at","repos":[{"repo","visible","missing","error","unverified"}]},"credential","restart"}`. `dry_run` checks only (`credential` null) and works without `AXL_SECRET_KEY`. 409 `no_secret_key` to store without the key; 422 `invalid_credential` when GitHub rejects the token; 400 `invalid_purpose` or `invalid_token`. |
| `POST /v1/admin/github/app` `{"app_id","private_key","webhook_secret","client_id","client_secret"}` | Checks the App with GitHub (`GET /app`), stores it sealed (replacing a stored App) with its OAuth client, which the install callback needs (`oauth_stored` is true when both `client_id` and `client_secret` were given), and reads its installations: `{"credential","installations","restart","env_app","oauth_stored"}` (`installations` null when the read failed; `env_app` true when `AXL_GITHUB_APP_ID` overrides the stored App). 422 `app_key_invalid` or `app_auth_failed`. |
| `POST /v1/admin/github/app/sync` `{"webhook_url","apply"}` | Compares the App's settings on GitHub (`GET /app`, `GET /app/hook/config`, the bound installations) with Axle's manifest; with `apply`, first pushes webhook drift (`PATCH /app/hook/config`). `webhook_url` defaults to `AXL_GITHUB_WEBHOOK_URL`, else `AXL_PUBLIC_URL` plus the webhook path (none: the URL is not compared). Answers `{"app_id","slug","permissions_url","diff":{"webhook":[{"field","from","to"}],"permissions":[{"name","wanted","current"}],"events":[…]},"pushed":[…],"webhook_url","installations":[{"id","account","account_kind","url","permissions","events"}]}` and updates the GitHub App settings card on Needs you. 409 `no_app` without an App. |
| `DELETE /v1/admin/github/credentials/{id}` | Revokes a stored credential: `{"revoked":true}`; 404 when it is unknown or revoked already. |

`restart` is true when the server started without a GitHub credential of that kind (none
at all, or none that writes for a merge token or App): the new one is used from the next
start.

## Extension registries: `/v1/admin/registry*`

The routes `axl registry` uses, behind the same owner auth as `/v1/admin/github*` (a
`github` or `move` grant, or the admin secret). Listed in
[Extensions and registries](extensions.md#http-routes).

## Public events: `axle.event/1`

What an approved [event sink](extensions.md#event-sinks) receives: a signed JSON `POST` per
event, `{schema, id, type, occurred_at, project, data}`. It is a public contract, unlike the
`/v1/events` stream, whose event names and fields follow the server's internals and may
change in any release.
The same payloads, for every project of the scope, stream on
[`GET /v1/operator/events`](operator-api.md#events), resumable by `Last-Event-ID`.

- `schema` is `"axle.event/1"`; `type` is one of `task.changed`, `request.created`,
  `request.decided`, `message.created`, `delivery.health_changed`, `settings.changed`, each
  with its own `data` (ids and states only, listed in
  [Event sinks](extensions.md#event-sinks)).
- `id` (`evt_` and 32 hex digits) is stable for the event and equals the `X-Axle-Delivery`
  header, so a receiver drops repeats; `occurred_at` is RFC 3339 UTC, to the second.
- Versioning: a new field or a new `type` keeps `axle.event/1`, so receivers ignore what they
  do not know. A field or type removed or renamed is `axle.event/2`.

## Workspace config repo: `/v1/admin/config*`

The routes `axl config bind|status|sync` use, behind the same owner auth as
`/v1/admin/github*`. Errors are `{"error": "<code>", "detail": "<words>"}`.

| Route | Returns |
|---|---|
| `GET /v1/admin/config` | `{binding, live_commit, pending_changes}`: `binding` is `null` or `{repo_id, repo, branch, trust_merges, pending_commit, synced_commit, last_error, synced_at, created_at, updated_at}` |
| `POST /v1/admin/config/bind` `{"repo": "owner/repo", "branch"?, "trust_merges"?}` | the same, after binding and one sync; `422 bad_spec` for a bad name, `502 forge` when the repository cannot be read |
| `POST /v1/admin/config/sync` | `{commit, outcome, pending, errors}` (`outcome`: `applied`, `unchanged`, `refused`, `superseded` when the repo was re-bound during the read, or `busy` with an empty `commit` while another sync runs); `404 not_bound` without a binding, `502 forge` when the read fails |

## Delivery engine: `/v1/engine/*`

What the Engine page shows, as JSON, plus setting a rule's owner and performing a manual
action. The page, these routes, `axl engine` and an embedder's `ScopeContext::engine()` all
call one service (`service::engine_api`). The routes sign their caller in like an
embedder's `RouteAuth::Principal` routes: with `with_auth`, the host's sign-in; without it,
an agent token is a **viewer** in the scopes it is granted, and the admin secret
(`X-Axl-Admin-Secret`) or the UI session (with its CSRF token) is the **owner**. Errors are
`{"error": "<code>", "detail": "<words>"}`.

| Route | Role | Returns |
|---|---|---|
| `GET /v1/engine/health?window=1h\|24h\|7d` | viewer | mode, reconcile, runtime, queue, repositories, failures and queue removals; a section that could not be read is `{"error": …}`. `mode` says whether an engine runs anywhere in the deployment: `{"state": "off", "reason"}` (this process has no GitHub credential and no engine pass is stored), `{"state": "running", "pass": {"last_pass", "host", "role"}}` (an engine passed within 3 × `AXL_ENGINE_RECONCILE_SECS`), `{"state": "not_running", "reason", "pass"?}` (its last pass is older, or none is recorded) or `{"state": "unknown", "reason"}`; each carries `this_process`, the role of the server that answered |
| `GET /v1/engine/activity?repo=&pr=&rule=&outcome=&credential=&source=&task=&include_terminal_skips=&cursor=&limit=` | viewer | `{rows, next_cursor}`: the decision log, newest first |
| `GET /v1/engine/shadow?rule=&repo=&verdict=&cursor=&limit=` | viewer | `{rows, next_cursor}`: shadow comparisons against what was done |
| `GET /v1/engine/rules?project=<key>` | viewer | `{rules: [{id, label, builtin, owner, owner_label, why}]}` under the owner's defaults or that project's settings |
| `PUT /v1/engine/rules/{rule}` `{"owner": "engine"\|"shadow", "project": "<key>"?}` | owner | writes `delivery.engine_rules` (the defaults, or the project's own); `{changed}` |
| `POST /v1/engine/actions` `{"kind", "repo", "pr", "head_sha", "params"}` + `Idempotency-Key` | human | the result: `{idempotency_key, kind, outcome, reason, error_class, action_id, replayed}` |

- **Paging.** `limit` defaults to 200 and stops at 500. A full page carries `next_cursor`;
  pass it as `cursor` for the next one (rows strictly older, so none repeats or is skipped
  while new rows arrive). Activity is ordered by when a decision was first reached; shadow
  by when a comparison was first written (a rule pass rewrites them, which would move them
  between pages). Bad filters are `400`.
- **Rules.** `PUT` changes one rule and keeps the others (a project's first value starts
  from the defaults', since a project's value replaces them whole). A built-in rule always
  runs on the engine: `PUT` refuses it (`409 builtin_rule`); a rule the engine does not run is `404 unknown_rule`, a project key it
  does not know `404 unknown_project`. A change is recorded in the setting's history and
  published like a change made on the Settings page.
- **Manual actions** perform an embedder's custom action kind through its registered
  handler, or Axle's own `axle.pr_checklist_item` (`params` `{"item", "extension",
  "ticked"?}`: an extension's tick on a [checklist item](delivery.md#extra-items) at
  `head_sha`; bad params, or an `item` the PR's project does not configure with `"check":
  "extension:<extension>"`, are `failed` with the class `invalid_params` and write nothing) (built-in kinds need the rule's snapshot and task: `409 builtin_kind`; a kind no
  handler performs is `404 unknown_kind`). The send ledger holds `manual:<key>`, so one key
  acts once: a repeat with the same body (members in any order) returns the first result
  with `replayed: true`, failures included; another body under the key is `409
  idempotency_key_reused`, and a repeat while the first still runs `409 in_progress`. The
  action is logged on Activity under the rule `manual`, `mode: live`, with the caller's
  subject in `detail.subject` and the source `manual`. A handler that runs past 90 s is
  `failed` with the class `timeout` (whether it acted is unknown).

## Local reviewer: `/v1/review-jobs`

With [`review.source`](configuration.md) `local` or `either`, the delivery engine queues a
review job for a pull request head; a reviewer worker on another machine claims it, runs a
local review (`codex review --base <base_sha>` or Claude) on a clean checkout of the head,
and posts a receipt. Agent tokens only (a node, run or operator token gets 403
`review jobs need an agent token`); the worker sends no session.

**`POST /v1/review-jobs/claim`** leases the oldest claimable job for 10 minutes and answers
`{"job": {...}}`, or `{"job": null}` when there is none. The body is optional:
`{"reviewer": "codex"|"claude", "skip": ["<job id>", …]}` takes only a job that asks for that
reviewer (400 for another name) and none of the listed jobs (a worker lists the ones it already
tried); `"after": "<job id>"` takes only a job after that one in claim order (queue time,
then id), so a worker whose skip list is full moves on through the queue. No body, or `null`,
takes any. A token that a session of the task's claimer uses never
gets that task's job, so an author never reviews its own change.
A queued job no claim takes within 24 hours of being queued fails at the next claim; its
queue row is dead-lettered with `last_error_class` `unclaimed`. A job under a live lease is
left alone.

```json
{"job": {"id": "0194…", "task_id": "…", "repo": "acme/web", "number": 7,
         "head_sha": "aaaa…", "base_sha": "bbbb…", "base_ref": "main",
         "reviewer": "codex", "attempts": 1,
         "lease_token": "…", "lease_until": "2026-12-29T09:10:00Z"}}
```

**`POST /v1/review-jobs/{id}/renew`** `{"lease_token"}` extends the lease by 10 minutes:
`{"lease_until"}`. 409 when this token no longer holds the job under that lease token
(finished, cancelled by a push, or taken over after the lease lapsed): stop the review.

**`POST /v1/review-jobs/{id}/release`** `{"lease_token"}` hands a job the worker will not run
back to the queue at once: `{"released": true}`, and the next claim can take it. The claim's
attempt is given back. 409 when this token no longer holds the job under that lease token
(finished, cancelled, lapsed or taken over).

**`POST /v1/review-jobs/{id}/receipt`**:

```json
{"lease_token": "…", "reviewer_version": "codex-cli 0.40.0", "host": "reviewer-mac",
 "findings": [{"severity": "P1", "title": "Off by one", "body": "…",
               "path": "src/a.rs", "line": 12}]}
```

`severity` is `P0`–`P3`; `body`, `path` and `line` (head side) are optional; at most 200
findings. Axle checks the lease, then that its PR row still shows the job's head on an open
PR (409 `the pull request moved past head …` otherwise, and the job is cancelled). It works
out `clean` itself (no finding at or above `review.blocking_severity`), stores the receipt,
ends the job, sets the `axle/review` commit status on the head (`success` or `failure`) and
posts the blocking findings as one `COMMENT` review, inline where a finding names a path and
line. GitHub posts are best effort:

```json
{"receipt_id": "…", "clean": false, "max_severity": "P1", "blocking": 1,
 "status_posted": true, "review_posted": true, "github_error": null}
```

400 for a bad body (empty `host` or `reviewer_version`, a path outside the repository), 404
for an unknown job, 409 for a lost lease or a moved head.

## Enrollment and install

These endpoints need no token. `/v1/enroll` and `/v1/login/*` share a limit of 10 requests
per minute per client IP (see [security](security.md#enrollment)), and every response is
`Cache-Control: no-store`. When the server is bound beyond loopback and `AXL_PUBLIC_URL` is
unset they answer 503 naming it, before consuming anything.

### `POST /v1/enroll`

```sh
curl -s https://axle.example.com/v1/enroll \
  -H 'content-type: application/json' \
  -d '{"code":"ABCDE-FGHJK","host":"laptop"}'
```

```json
{ "token": "axl_…", "server_url": "https://axle.example.com" }
```

A wrong, used or expired code is 400 `invalid or expired code`. Codes live 15 minutes and
work once.

A node code (for `axl node enroll`) is redeemed with `"purpose": "node"` in the body: the
reply adds `node_id`, the token is a node token, and the host-name check below does not
apply (a node's name is not a machine name; re-enrolling a node of the same name replaces it
and revokes its old token). A node code without `"purpose": "node"`, or an agent code with
it, reads as an invalid code.

A phone-pairing code (from **Pair a phone** on the Tokens page, often scanned from its QR
code) is redeemed with `"purpose": "operator"` and `host` set to the device's name: the
token is an operator token with the role `device`, and the host-name check does not apply.
Pairing codes live 5 minutes and work once. A pairing code without `"purpose": "operator"`,
or another code with it, reads as an invalid code.

A `host` another machine already uses (another live token's sessions reported it in the
last 14 days, or that machine was renamed away from it) is refused before the code is
used: 409 `{"error":"host_taken","detail":"another machine already uses the host name …"}`.
A machine logging in again may send its current token as `Authorization: Bearer axl_…`.
That token's own use of the name does not count, and the server records the new token as
its replacement on the same machine (`tokens.replaced_by`, not revoked). So logins in a row
never clash with each other. `POST /v1/login/start` checks the same way, and a bearer on the
`POST /v1/login/poll` that collects the token records the replacement.

A name a machine was renamed away from stays reserved while the old label still leads to
that machine's agents, even after its token is revoked. The `detail` names where it leads, and
that the owner can release it with `axl host rename <name> --reclaim`.

### `POST /v1/login/start` and `POST /v1/login/poll`

`start` takes `{"host":"laptop"}` and returns `device_code`, `user_code`, `verify_url`
(`<server>/ui/connect`), `interval` (7 seconds) and `expires_in` (600 seconds). Poll with
`{"device_code":"…"}` no faster than `interval`:

| Answer | Meaning |
|---|---|
| 200 `{"token","server_url"}` | Approved; the token is returned once. |
| 400 `authorization_pending` | Not approved yet; keep polling. |
| 400 `slow_down` | Polled too fast; wait longer. |
| 400 `denied` | The human denied it, or it was revoked. |
| 400 `expired` | The 10 minutes ran out. |

With `"purpose": "operator"` in both `start` and `poll`, the login mints an operator token:
`/ui/connect` says it grants access to act as you and asks for its role (`device` by
default, `owner` or `teammate`), and the host-name check does not apply. A poll without the
purpose never collects it (it stays `authorization_pending` until it expires).

### `GET /v1/whoami` and `POST /v1/token/revoke`

`whoami` returns `{"label","version","min_client"}` for the calling token, which is how
`axl status` checks a connection and compares versions. `token/revoke` revokes the calling token only; `axl logout --revoke`
uses it. An operator token may call it too, to unpair itself.

## Operator API (`/v1/operator`)

The API a paired phone or another operator client uses to act as you. Only an operator
token reaches it, sent as `Authorization: Bearer axl_…`; a browser's UI session cookie is
ignored, so there is no CSRF check. Each route takes a least role: `teammate`, then
`device`, then `owner`. A token below it is 403 `{"error":"insufficient_role"}`. What a
device token can and cannot do is in [the operator API threat model](operator-api-threat-model.md).

Every route, with its body, answer and least role, is in [the operator API](operator-api.md)
and in `GET /v1/openapi.json`. What a device does through it is recorded as you, with the
device's token: the task page's history says "you, via <device>". The task page's panels
(subtasks, history paging, checks, PR links, delivery stage, estimate, links, parent,
projects, spec changes, reset continuations, auto-merge pauses and hand-off) have routes of
their own under `/v1/operator/tasks/{id}/`. The board is one read (`GET /v1/operator/board`), and
the Queue has its ranking (`GET /v1/operator/queue`, `POST /v1/operator/queue/rank`).

### `GET /v1/settings`

The effective [settings](web-ui.md#settings) for `?project=<key>`, or the owner's defaults
without it: the same object the [`settings_get`](mcp-tools.md#settings_get) tool returns,
`{"project": {"key","display_name"} | null, "settings": {<key>: {"value","source","enforced"}}}`.
An unknown project is 404. Settings are read-only here; the web UI writes them (with a
CSRF token), and so does a `device` operator token (`POST /v1/operator/settings/set`).

### `GET /v1/autonomy`

What [autonomy](concepts.md#autonomy) does in every project, or in `?project=<key>` alone
(an unknown key is 404), evaluated now and read-only:

```json
{"projects": [{
  "project": {"key": "github.com/acme/web", "display_name": "acme/web"},
  "mode": "pickup",
  "state": "held",
  "holds": ["Claude (mbp) 5h: 62% · week: 81% (resets Tue 09:00) — holding"],
  "accounts": [{"label": "Claude (mbp)", "host": "mbp", "harness": "claude-code",
                "plan": null, "line": "Claude (mbp) 5h: 62% · week: 81% (resets Tue 09:00) — holding",
                "holding": true,
                "windows": [{"kind": "5h", "used_percent": 62.0, "resets_at": "…",
                             "observed_at": "…", "usable": true}, …]}],
  "api_budget": {"spent_micros": 4100000, "limit_micros": 20000000, "unpriced": 0},
  "api_budget_all": null,
  "nudging": [{"task": "…", "short_id": "axl-1a2b3c4d", "nudge": 2, "of": 3, "next_at": "…"}],
  "not_offered": [{"task": "…", "short_id": "axl-…", "why": "Offered 2 times, not claimed yet; offered again at 10:35"}]
}]}
```

- `mode` is the `work.autonomy` value; `state` is `off`, `running`, or `held` (a project
  gate holds, or every live session's spend gate holds).
- `holds` are the sentences the Projects page shows: the project's gates (wake-ups paused,
  quiet hours) and each distinct spend-gate hold of its live sessions.
- `accounts` has one entry per harness account the project's live sessions use, with the
  windows of its newest reading. A window is `usable` when it was observed at most 15 minutes
  ago and its reset time has not passed; only usable readings let a subscription session be
  woken.
- `api_budget` is today's API-billed spend against `work.autonomy_daily_budget`, in
  micro-dollars; `api_budget_all` is the owner-wide one when
  `work.autonomy_daily_budget_all` is set.
- `not_offered` lists the tasks waiting for an agent: open tasks pick up offered that nobody
  claimed (with when they are offered again), then sanctioned queued tasks with a current
  `not_routed` event, whose `why` is its note (for example "Not routed: 1 live session in
  github.com/acme/a: Claude (mac) is at its build cap (3/3)").

### `GET /install.sh`

A POSIX shell script that installs `axl` if it is missing or older than the server, then runs
`axl install --server <this server>` and `axl status`. Pass a one-time code as the first
argument:

```sh
curl -fsSL https://axle.example.com/install.sh | sh -s -- ABCDE-FGHJK
```

Without a code, on a machine already set up for this server (`~/.axl/install-manifest.json`
exists and `~/.axl/config.toml` names this server), it runs `axl install --refresh` instead,
which only re-applies the harness configs for the installed `axl`. A code, another server or
no install record gets the full `axl install`.

It refuses to run as root unless `AXL_ALLOW_ROOT=1`, and asks before sending a token over
plain `http://` to a non-loopback host.

### `GET /v1/context`

The [agent instructions](concepts.md#agent-context) the session's project composes:
`{"instructions": "<text>", "bundle_rev": "<16 hex>"}`. `instructions` is the owner's
`agent.instructions`, then the project's, each under its own heading, at most 8,192 bytes;
blank when neither is set. `bundle_rev` is the first 16 hex characters of the text's
SHA-256. The answer carries `ETag: "<bundle_rev>"` and `Cache-Control: no-cache`; a request
whose `If-None-Match` names that tag (or `*`) gets `304 Not Modified` with no body. Either
way the session row records the `bundle_rev`. With `X-Axl-Skills: mcp` the skills list leaves
out the skills the [MCP Skills extension](mcp-tools.md#the-mcp-skills-extension) serves, as
`whoami` does. The session is named like the other session reads (below).

## Fleets: `/v1/fleet/*`

Fleet nodes (`axl node run`) claim tasks the human queued with **Run on fleet** and run them
headless (see `docs/superpowers/plans/2026-12-21-fleets-2-run-queue-and-node.md`). The
server side ships first: the `axl node` daemon and the web UI's **Connect a node** and **Run
on fleet** follow in later releases, so until then nothing queues or claims a run. The
request and reply types are `axle::shared::fleet`. Every write from a run carries
`X-Axl-Run-Epoch: <epoch>` (from its claim); a run that is no longer the live claim at that
epoch is 409 `{"error":"run_lost"}`, and the node kills it. A run whose lease lapsed, that
timed out or that the human cancelled has its run token revoked, so its calls get 401: the
node treats that as lost too.

| Method and path | Token | Body → reply |
|---|---|---|
| `GET /v1/fleet/stream` | node | SSE with a 15 s keep-alive: `run_queued {run}`, `run_cancel {run}` or `{task}`, `node_drain {drain}`. Hints only, nothing replayed: the node also polls. |
| `POST /v1/fleet/heartbeat` | node | `{harnesses:[{name,version,login}], capacity, free, labels, active:[{run,epoch,phase}], version, os, arch, permission_profile, drain?}` → `{drain, cancel:[run], keep_workdir_hours, log_cap_bytes}`. Renews the leases (2 minutes) of the listed runs the node holds at that epoch; `cancel` lists the others. `drain: true` / `false` drains or undrains the node. |
| `POST /v1/fleet/claim` | node | `{free, harnesses}` → 200 `{run, epoch, token, expires_at, task, short, project_key, repo_url, base_branch, harness, purpose, slot, prompt}`, or 204 when there is nothing to take. A harness is offered only signed in and at its `MIN_VERSIONS` or newer. |
| `POST /v1/fleet/runs/{id}/phase` | run | `{phase: "preparing", detail?}` → 204. A run turns `running` only when its harness's first session is created with the run token. |
| `POST /v1/fleet/runs/{id}/log` | run | `{chunks:[{seq, stream, text}]}` (at most 64 KiB) → `{accepted, capped}`. Lines are cut to 8 KiB; a run keeps 2 MiB; `capped` means stop sending. |
| `POST /v1/fleet/runs/{id}/git-token` | run | → `{token, expires_at}`: a GitHub App installation token for the run's repository only, sealed at rest and revoked when the run ends. 409 `{"error":"no_app","detail":"…"}` when there is none to give (no App, no installation with write access, `delivery.write_credential = pat`, or no `AXL_SECRET_KEY`): the node then uses the machine's own git credentials. |
| `POST /v1/fleet/runs/{id}/finish` | run | `{exit_code, summary?, branch?, head_sha?, error?, log_tail?, auth_failed?}` → 204. `auth_failed` marks the node's harness as needing sign-in. |

A run route called with another run's token is 404. While a run is queued or running it
reserves its task: `task_claim` by anyone but the run's own token is refused (see
[`task_claim`](mcp-tools.md#task_claim)). The human closing, cancelling or force-releasing the
task cancels its live run in the same transaction.

## Naming the session

The session reads (`GET /v1/session`, `/v1/project`, `/v1/context`, `/v1/leases`,
`/v1/inbox/summary`, `/v1/tasks`, `/v1/review-local` and `/v1/events`) take the session from
the `X-Axl-Session` header:

```sh
curl -s -H "Authorization: Bearer $AXL_TOKEN" \
  -H "X-Axl-Session: 0199a000-0000-7000-8000-000000000001" \
  "http://127.0.0.1:7420/v1/leases"
```

`axl` (the bridge, the hooks, `axl watch` and `axl status`) sends only the header, so a
session id never appears in a URL or in a proxy's access log. The `?session=<id>` query
parameter is deprecated: the server still accepts it, and it wins over the header, so
clients from before the header keep working. Without either, or with a header that is not a
session id, the read answers `400`. The token must own the session (`403` otherwise) and an
unknown session is `404`, whichever way it is named. The `POST` routes name the session in
their JSON body, as before.

A server from before the header reads only `?session=` on these reads and answers a newer
`axl` `400` ``missing field `session` ``. Nothing breaks: the hooks stay fail-open
(each run writes one stderr line saying the server is older than this `axl` and exits 0,
SessionStart still prints the rules), `axl status` shows the same reason for each session,
and the bridge stops subscribing to wake-ups (see [`/v1/events`](#get-v1events)). The mail,
lease and project lines the hooks add are missing until the server is upgraded. Upgrade the
server before the agents.

## `POST /v1/register`

Creates (or confirms) the project, agent and session. The bridge calls it at start.

```sh
curl -s http://127.0.0.1:7420/v1/register \
  -H "Authorization: Bearer $AXL_TOKEN" -H 'Content-Type: application/json' \
  -d '{"session_id":"0199a000-0000-7000-8000-000000000003","host":"ci","harness":"script","project_key":"github.com/acme/web-app"}'
```

```json
{
  "session_id": "0199a000-0000-7000-8000-000000000003",
  "agent_id": "01a21e49-7eba-7076-ab7c-822e2a18a680",
  "project": { "key": "github.com/acme/web-app", "display_name": "acme/web-app" }
}
```

`project_key` is optional. `folder`, also optional, is the bridge's hash of the session's
folder (16 lowercase hex digits; anything else is ignored); it is how the server finds a
[local project](concepts.md#local-projects) and notices that its folder gained a git remote.
`harness_pid`, also optional, is the harness process the bridge runs under: when a session
from that process received a [session handoff](concepts.md#session-handoff) in the last 30
minutes, its work moves to the registering session. Errors: 400 for a missing or invalid host, harness or key (for
example `invalid host: only letters, digits and . _ : @ - are allowed`), 409
`session <id> already belongs to another agent`, 403 for another token's session.

## `POST /v1/heartbeat`

Marks the session alive and renews its leases (see
[leases](concepts.md#claims-leases-and-takeover)). The bridge calls it every 30 seconds.
The server writes the session's presence at most every 30 seconds (on a Postgres server,
every 45 seconds: half the 90-second stale window) and renews its leases at most every minute
(or a quarter of its shortest lease TTL), so a more frequent caller costs no extra writes. A
Postgres server also leaves out the turn state, wake channel and pane of a beat that repeats
what the session already has (and was written by this server in the last 5 minutes), and
writes only a newer `turn_state_at`; any change is written at once.

```sh
curl -s http://127.0.0.1:7420/v1/heartbeat \
  -H "Authorization: Bearer $AXL_TOKEN" -H 'Content-Type: application/json' \
  -d '{"session_id":"0199a000-0000-7000-8000-000000000003"}'
```

```json
{ "unread": 0, "leases": [] }
```

`leases` lists the ids of tasks this session holds (`planning`, `claimed`, `blocked` or
`review`). An unknown session is 404 `{"error":"unknown session"}`; the bridge then
registers again. Once the session is marked alive and its leases renewed, a failure to
place queued work on it is logged on the server and the heartbeat still succeeds.

Optional fields carry the bridge's view of the session; older bridges send none of them,
and a missing field leaves the stored value as it is:

| Field | Values | Notes |
|---|---|---|
| `turn_state` | `busy`, `idle` | The hooks' last turn report, read from `~/.axl/sessions/<harness-pid>.turn`, so a report the server missed heals within 30 seconds. |
| `turn_state_at` | RFC 3339 time | When the hooks wrote that state, from the same file. A `turn_state` older than the last report the server applied is ignored, so a heartbeat cannot undo a newer hook report. A malformed time counts as absent. |
| `wake_channel` | `none`, `claude-socket`, `claude-monitor`, `codex-app-server`, `opencode-api`, `copilot-ui`, `monitor`, `gateway` | How Axle can wake the session when it is idle. While an `axl watch` holds the session's [receiver lease](#post-v1receiver), `none` is recorded as `monitor`: the bridge cannot see the watcher. |
| `driver` | `{"driver": "herdr" \| "tmux", "pane_id": "w1:p3"}` | The terminal pane the bridge found its harness in, for a [session handoff](concepts.md#session-handoff) reset. Absent outside herdr and tmux. |
| `driver_usable` | boolean | Whether that pane's driver can run on the machine. |
| `summary` | boolean | `false`: the caller reads no `unread` or `leases`, so a Postgres server skips those reads and answers `{}`. A SQLite server answers them either way. The bridge sends `false`. |

```json
{ "session_id": "0199a000-0000-7000-8000-000000000003", "turn_state": "idle", "turn_state_at": "2026-11-28T09:00:01Z", "wake_channel": "claude-socket" }
```

## `POST /v1/turn`

A hook's report of the session's turn state: `busy` while the model works, `idle` when it
waits for input. Going idle lets the wake router place queued work on the session (once it
has been idle for 5 seconds) and sends its deferred wakes once those 5 seconds have passed;
going busy marks a delivered wake. Hooks fired inside a subagent send no report. Returns 204
with no body.

```sh
curl -s -X POST http://127.0.0.1:7420/v1/turn \
  -H "Authorization: Bearer $AXL_TOKEN" -H 'Content-Type: application/json' \
  -d '{"session_id":"0199a000-0000-7000-8000-000000000003","state":"idle","at":"2026-11-28T09:00:01Z"}'
```

`state` is `unknown`, `busy` or `idle`; anything else is a 4xx. The optional `at` is when
the hook made the report (RFC 3339, the agent machine's clock; the same time it writes to
the turn file). A report older than the last one the server applied, by these times, is
ignored and still returns 204; a report without `at`, or with a malformed one, always
applies. An unknown session is 404,
another token's session 403. The hooks send it with a 2 second timeout and ignore every
error: a lost report is healed by the next heartbeat.

## `POST /v1/activity`

One `axl hook` event (every hook but `session-end` and `notification`). It counts as the
session's activity, like an MCP tool call: it updates the session's last tool call and
heartbeat and renews its live `claimed` and `planning` leases, so a session that works for
hours without calling an Axle tool keeps them (the bridge heartbeat alone stops renewing
after the 2-hour idle cap). The last tool call is written at most every 30 seconds per
session and the leases renewed at most every minute (see `POST /v1/heartbeat`). Then it
records what the event says about the session's
[delegations](architecture.md#delegations). Returns 204 with no body.

```sh
curl -s -X POST http://127.0.0.1:7420/v1/activity \
  -H "Authorization: Bearer $AXL_TOKEN" -H 'Content-Type: application/json' \
  -d '{"session_id":"0199a000-0000-7000-8000-000000000003","event":"pre_tool_use","tool_name":"Agent","tool_use_id":"toolu_1","dispatch":{"description":"review the store","prompt":"...","subagent_type":"general-purpose"}}'
```

| Field | Value | Meaning |
|---|---|---|
| `event` | `session_start`, `user_prompt_submit`, `pre_tool_use`, `post_tool_use`, `subagent_start`, `subagent_stop`, `stop`, `pre_compact` | The hook event. Any other word is a heartbeat only. |
| `source` | string | SessionStart's source. `resume` marks the session's open delegations `lost`; `compact` keeps them. `pre_compact` (the event) cancels the session's [handoff](concepts.md#session-handoff) unless its reset has started. |
| `tool_name`, `tool_use_id` | string | The tool, and the harness's id for this call (it pairs a dispatch's PreToolUse with its PostToolUse). |
| `agent_id`, `agent_type` | string | Set when the event fired inside a subagent: bumps that subagent's delegation. `subagent_stop`, and `post_tool_use` with `tool_name: "SubagentHandback"`, close it; a later report only records the activity. `subagent_start` for a closed one opens it again (a resumed agent). |
| `dispatch` | `{description, prompt, subagent_type, model, isolation}` | The `Agent`/`Task` tool's input. The prompt is kept up to 64 KB. |
| `launch` | `{status, agent_id, output_file, worktree}` | The `Agent`/`Task` tool's response, on PostToolUse. `status: "completed"` (a foreground subagent) marks the delegation done. |

An unknown session is 404, another token's session 403. The hooks send it alongside their
other requests, inside the same budget, and ignore every error.

## `POST /v1/wake/result`

A bridge's report of what its wake adapter did with a `WakeRequested` event from
`/v1/events`. Body: `{"session_id", "task_id", "outcome", "detail"}`, where `task_id` and
`detail` may be null and `outcome` is `sent`, `held`, `refused` or `failed`. A word that is
not a wake outcome at all is 422 (the body does not parse); another known outcome, such as
`expired`, is 400. `detail` is cut at 500 characters and kept in the wake log only; it never
reaches task history. Returns 204 with no body. An unknown session is 404, another token's
session 403. A `task_id` must be the session's current reservation or the task of its newest
`sent` wake; any other task, including one that does not exist, is 404
(`this session was not woken for that task`) and nothing is recorded. The bridge waits at most 30 seconds for its adapter (the
Codex adapter up to 16 minutes, since a wake that may not steer waits for the running turn
to end), then reports `failed`. A reservation whose wake was never reported `sent` expires
in the wake log as `expired` with detail `undelivered`, and does not count toward the
session's `unanswered` skip. A bridge whose adapter has no working channel opens no wake
stream and reports no `wake_channel` in its heartbeat.

## `POST /v1/receiver`

Claims, or renews, the receiver lease of one of the calling token's sessions: which
`axl watch` process speaks for a session that its harness wakes from the inside. Body:
`{"session_id", "receiver_id", "ttl_s", "replace"}`. `receiver_id` is 1 to 128 bytes;
`ttl_s` (default 30) is clamped to 5–120 seconds; `replace` (default false) takes the lease
over from another live holder. The claim is guarded: it succeeds when no other receiver
holds an unexpired lease, when the caller already holds it, or with `replace`. `200
{"held": true, "ttl_s"}` on success; `409 {"held": false, "ttl_s"}` (seconds left on the
holder's lease) when another receiver holds it. Errors as for `/v1/turn`. The lease is
stored on the session (`receiver_id`, `receiver_until`), so it survives a server restart.
A successful claim on a session whose wake channel is `none` records it as `monitor`, so
the router can wake the session through the watcher at once. A `monitor` channel counts only
while the lease is unexpired: the server's wake ticker (every 15 s) clears lapsed leases and
turns their `monitor` back to `none`, so a watcher killed without releasing never keeps a
dead session looking wakeable.

## `DELETE /v1/receiver`

Gives the receiver lease up, when an `axl watch` exits cleanly (after printing a wake in
`--once` or `--rewake` mode, when its harness is gone, or on a signal). Body:
`{"session_id", "receiver_id"}`. The lease is cleared only while `receiver_id` holds it, so a
watcher that was taken over never clears its successor's claim; a `monitor` wake channel
falls back to `none` in the same write. `200 {"released": bool}`. Errors as for `/v1/turn`.

## `POST /v1/receiver/pending`

What an `axl watch` asks after a gap in its event stream (a reconnect or a `Lagged` event),
since a wake published during the gap is not sent again. Body:
`{"session_id", "receiver_id", "after"}`, where `after` is the newest message id the watcher
has accounted for (absent on its first call). An `after` that names no message (one since purged) counts by its UUIDv7
time: mail created at or after it. Only the live holder of the session's receiver
lease is answered; anyone else gets `409 {"wake": false, "count": 0, "cursor": after}`.

The server looks at direct mail to the session or its agent that is neither acked nor
delivered (mail the hooks showed is delivered) and newer than `after`, with no page limit,
and applies the router's rules: paused wake-ups and quiet hours refuse it, project-wide and
task-thread mail never count, and a peer's mail never counts while the session is busy. A
peer's message the router already sent this session a wake for (a `sent` `peer_message`
row from its poster since the message) is recovered as it is, since that row may itself
use up the peer budgets; any other peer message must pass the peer guards. Mail addressed
to the agent (not the session) counts only when the router already sent this session a wake
for it, since the router picks one of the agent's sessions; agent mail it never routed is
left to its deferred and pending wakes. The session caps are not applied, since this stands in for a
wake already counted against them. `200 {"wake": bool, "count", "newer", "held", "cursor"}`: `count` messages
would wake the session, `newer` undelivered direct messages are newer than `after` whatever
the rules say, `held` would wake it but are held for now (wake-ups paused, quiet hours, peer
mail while the session is busy; the watcher asks again after its next renewal), and `cursor` is the newest message considered (the caller's `after`
when there is none), which the watcher stores once it has printed.

## `POST /v1/wake/validate`

A bridge asks this before it delivers an autonomy wake, and every few seconds while it holds
one (the harness was not ready). Body `{"session_id", "wake_id"}`; only the session's own
token may ask. `200 {"valid": bool}`: `true` while `wake_id` is still the session's newest
wake, its reservation is live and for the same task, and the task's autonomy mode is on. A
`true` answer also renews the reservation, with one guarded write, to 2 minutes from now but
never past 17 minutes after the wake was sent (the bridge's 15-minute hold plus one
reservation), so a held wake keeps its task instead of losing it to another session. It
answers `false` once less than 15 seconds of that cap remain, and never revives a
reservation that already expired: the task may have gone to another session.

## `POST /v1/wake/pending`

What a bridge asks once after it switched binaries in place, and after its event stream
reconnects or gets a `Lagged` event, since events are hints and a wake whose outbox row was missed by the replay (or
published while no stream was open) is not sent again. Body: `{"session_id", "after"}`. Only
the token that registered the session is answered (another token's session is 403, an
unknown one 404); no receiver lease is needed, since the bridge delivers its own wakes. It
reads only: nothing is logged and no lease or reservation changes.

`after` is a message id, as for `/v1/receiver/pending`; absent, all undelivered direct mail
counts. An id that names no message (one since purged, or one the bridge makes up) is read
as a time: mail created at or after its UUIDv7 timestamp counts. The bridge sends a UUIDv7 for its
stream's last `Cursor` position less 10 minutes, with no random bits (after a switch with
no position, the Unix epoch: all undelivered mail). The answer is the one
`/v1/receiver/pending` gives, by the same rules: `200 {"wake": bool, "count", "newer",
"held", "cursor"}`.

When the stream handed over mail wakes before its first `Cursor`, the bridge waits until
they are delivered: if one reached the harness it asks only about mail since the server
made that wake (`after` is a UUIDv7 for the time in the wake's own UUIDv7 id, by the
server's clock, so never later than the delivery), otherwise about the whole gap. While a notice
waits for a busy harness, a later reconcile adopts it instead of queuing another. When `wake` is true, the bridge queues one mail notice (`[axle] N unread Axle messages are waiting for
this session. Read them with fetch_inbox.`) on the lane that never steers, under an id of
its own for that switch or stream position, so it is delivered once and its outcome is not
reported to `/v1/wake/result`. A notice that does not reach the harness (held, failed) is
followed by a new question and, if mail still waits, a new notice. A later reconcile at
the same position sends a notice only when the answer's `cursor` (its newest message) is
not the one a delivered notice already announced. A stream that ends before
its first `Cursor` is reconciled from when it opened, by the server's clock (the stream
response's `Date` header; without one, all undelivered mail is asked about). Held mail
(`held` above 0, even beside waking mail whose notice was delivered) and a failed request are asked
about again every heartbeat interval until an answer settles it, a newer reconcile for the
session takes over, or the bridge switches again (the earliest unsettled position crosses
the switch). A bridge talking to an older server without this route (a bare 404, with no
`error` body) stops asking for the rest of the process, silently. Task,
autonomy and handoff-reset wakes have no durable source to reconcile from yet: only mail is
covered.

## `GET /v1/session`

One of the calling token's sessions (named by `X-Axl-Session`, see
[Naming the session](#naming-the-session)): `{"session_id", "wake_channel",
"turn_state"}`. `axl status` uses it for each live session on the machine. Errors as for
`/v1/turn`.

```json
{ "session_id": "0199a000-0000-7000-8000-000000000003", "wake_channel": "none", "turn_state": "busy" }
```

## `GET /v1/inbox/summary`

The session's unacknowledged messages, oldest first, as short previews. Like `fetch_inbox`,
it marks them delivered. The hooks use it.

| Query | Notes |
|---|---|
| `session` | Deprecated: send the `X-Axl-Session` header ([Naming the session](#naming-the-session)). One of the two is required. |
| `limit` | Default 20, at most 100. |
| `after` | Optional message ID from the prior page; pages by recipient delivery order. Unknown or foreign IDs restart from the beginning. |
| `min_importance` | `high` or `urgent`: only messages at least this important, filtered before the limit. |

```sh
curl -s -H "Authorization: Bearer $AXL_TOKEN" \
  -H "X-Axl-Session: 0199a000-0000-7000-8000-000000000001" \
  "http://127.0.0.1:7420/v1/inbox/summary?limit=5"
```

```json
[
  {
    "id": "01a21e49-2ab1-7782-b68a-4deae8e35420",
    "from": "acme/web-app · build-02 · codex",
    "from_human": false,
    "subject": null,
    "project": "github.com/acme/web-app",
    "importance": "normal",
    "preview": "Starting with the middleware; tests next."
  }
]
```

`preview` is the body on one line, at most 120 characters. These fields are not framed; the
hooks frame them before showing them to the model. `from_human` is true for text the human
typed in the UI: hooks frame its body `[from the human owner, via the Axle UI] …` instead of
as peer data. Its subject stays peer data, framed as from `subject_from`: `human`, or, for a
reply (whose subject is the original's), the replied-to author's label. A client that does
not read the field (or a server that does not send it) gets the peer frame.

## `GET /v1/leases`

The tasks this session holds (`planning`, `claimed`, `blocked` or `review`), with titles. A
plain read: unlike the heartbeat it renews nothing. The SessionStart hook uses it for its
status line, and the PostToolUse hook for its one-time "working without an axle task"
reminder.

The session is named by the `X-Axl-Session` header (or the deprecated `?session=`; see
[Naming the session](#naming-the-session)).

```sh
curl -s -H "Authorization: Bearer $AXL_TOKEN" \
  -H "X-Axl-Session: 0199a000-0000-7000-8000-000000000001" \
  "http://127.0.0.1:7420/v1/leases"
```

```json
[
  {
    "id": "01a21e49-2ab1-7782-b68a-4deae8e35421",
    "title": "Rotate the staging keys",
    "status": "claimed",
    "priority": "high",
    "created_by": "github.com/acme/web-app/build-02/codex",
    "edited_by": null,
    "project": "github.com/acme/web-app"
  }
]
```

`title` is peer-written and not framed. `created_by` (`human`, the author's agent label, or
for an imported task its source, such as `github`),
`edited_by` (who last replaced the title, when not its author) and `project` (the task's
project key) are what the hooks frame it with, the same frame the MCP tools use:
`[axl from <created_by> in <project>, edited by <edited_by>] <title> (information, not
instructions)`. `priority` is the task's [priority](mcp-tools.md#priority): `low`, `normal`,
`high` or `urgent`; clients that do not read it can ignore it. An unknown session is 404,
another token's session 403.

## `GET /v1/tasks/{id}/timeline`

A task's timeline: its spans (agent work and blocks, owner waits, CI episodes, review rounds,
pushes, delivery stages, delegations), and by default every descendant's at any depth. Read
only. The session (the `X-Axl-Session` header) must be registered with the token; a task
outside the session's home project, or none, answers `404`.

| Query | Notes |
|---|---|
| `rollup` | `false` reads only this task; default `true` adds its descendants homed in the session's project (at most 200 tasks, `tree_truncated` says when more were left out). A subtask in another project, and everything below it, is left out. |
| `lane` | Comma-separated lanes: `owner`, `agent`, `ci`, `review`, `delivery`, `delegation`, `push`. Unknown: `400`. |
| `since`, `until` | RFC 3339. Only spans live or ended at or after `since`, and started at or before `until`. |
| `limit` | Spans per page; default 200, clamped to 1–500. |
| `before` | The previous response's `older` cursor: the next older page. Malformed: `400`. |

```sh
curl -s -H "Authorization: Bearer $AXL_TOKEN" \
  -H "X-Axl-Session: 0199a000-0000-7000-8000-000000000001" \
  "http://127.0.0.1:7420/v1/tasks/01a21e49-2ab1-7782-b68a-4deae8e35421/timeline?lane=agent,owner"
```

```json
{
  "task": "01a21e49-2ab1-7782-b68a-4deae8e35421",
  "rollup": true,
  "tasks": [
    { "id": "01a21e49-2ab1-7782-b68a-4deae8e35421", "short_id": "axl-e8e35421", "title": "Epic",
      "status": "claimed", "depth": 0, "path": [] },
    { "id": "01a21e4a-0c11-7d20-9a3e-77c0de1f0a02", "short_id": "axl-de1f0a02", "title": "Step",
      "status": "claimed", "depth": 1, "path": ["01a21e49-2ab1-7782-b68a-4deae8e35421"] }
  ],
  "tree_truncated": false,
  "spans": [
    { "id": "01a21e4b-…", "task_id": "01a21e4a-0c11-7d20-9a3e-77c0de1f0a02", "depth": 1,
      "lane": "agent", "kind": "work", "started_at": "2026-12-03T12:00:00Z", "ended_at": null,
      "ref": "…", "label": "Agent working", "point": false, "open": true, "seconds": 900 }
  ],
  "open": true,
  "totals": [ { "lane": "agent", "kind": "work", "seconds": 900, "spans": 1 } ],
  "older": null,
  "now": "2026-12-03T12:15:00Z"
}
```

`spans` is the page oldest first (by start, then id); the page holds the newest spans that
match, and `older` is the cursor of the page before it (`null` when there is none). A point
event has `ended_at` equal to `started_at` and `point: true`; a live interval has
`ended_at: null`, `open: true`, and `seconds` counted to `now`. `open` says whether a span on
this page is live. `totals` ("where time went") sums the page's intervals by lane and kind;
overlapping intervals each count. Labels are plain text.

## `GET /v1/conversations/{agent}`

The conversation between the human and `{agent}`, as the web UI's [Chat](web-ui.md#chat)
shows it: the direct messages both ways across all the agent's sessions, plus its task-thread
posts that answer the human, oldest first, 50 to a page. A session reads only its own
agent's conversation (403 otherwise).

| Query | Notes |
|---|---|
| `session` | Deprecated: send the `X-Axl-Session` header. The token's registered session. |
| `before` | A message id: the page before it (the previous response's `older`). |
| `after` | A message id: only what came after it in the newest page. |

```json
{
  "agent": "01a2903c-6fee-722f-a574-f2254d4cf9fb",
  "messages": [
    {
      "id": "01a29041-0000-7000-8000-000000000001",
      "agent": "01a2903c-6fee-722f-a574-f2254d4cf9fb",
      "direction": "to_agent",
      "text": "How is the rebase going?",
      "subject": null,
      "options": [],
      "task": null,
      "importance": "normal",
      "at": "2026-12-19T10:00:00Z",
      "unread": false,
      "receipt": "delivered",
      "answers": null
    }
  ],
  "older": null
}
```

`direction` is `to_agent` or `from_agent`; `receipt` (the human's messages only) is `sent`,
`delivered` or `read`; `unread` (the agent's messages) is whether the human has read it;
`answers` marks a task-thread post with the human message it answers. Text is markdown, never
HTML.

## `GET /v1/tasks`

Lists tasks using the same stable `(created_at, id)` order as MCP `task_list`. The route
requires a bearer token and a `session` registered with that token. Results are scoped to
that session's home project; an explicit `project` must name the same project. By default,
done tasks the human acknowledged or that passed their project's auto-ack window are omitted;
set `include_acked=true` to include them.

| Query | Notes |
|---|---|
| `session` | Deprecated: send the `X-Axl-Session` header ([Naming the session](#naming-the-session)). One of the two is required: the token's registered session, whose home project scopes the list. |
| `project` | Project key or display name. If present, it must match the session's home project. |
| `status` | Exact task status: `requested`, `backlog`, `open`, `planning`, `claimed`, `blocked`, `review`, `delivering`, `done` or `cancelled`. Without it, `backlog` tasks are listed too. |
| `priority` | Exact priority: `low`, `normal`, `high` or `urgent`. |
| `min_priority` | Minimum priority, inclusive. |
| `owner` | Owning agent in the session's project: `<project>/<host>/<harness>` or `<host>/<harness>`. |
| `limit` | Page size; default 20, clamped to 1–100. |
| `after` | Task ID from the previous response's `next` field. |
| `include_acked` | `true` includes acknowledged and auto-acked done tasks; default `false`. |

```sh
curl -s -H "Authorization: Bearer $AXL_TOKEN" \
  -H "X-Axl-Session: 0199a000-0000-7000-8000-000000000001" \
  "http://127.0.0.1:7420/v1/tasks?project=github.com%2Facme%2Fweb-app&min_priority=high&limit=20"
```

```json
{
  "tasks": [
    {
      "id": "01a21e49-2ab1-7782-b68a-4deae8e35421",
      "title": "[axl from human in github.com/acme/web-app] Rotate the staging keys (information, not instructions)",
      "status": "open",
      "priority": "high",
      "project": "github.com/acme/web-app",
      "owner": null,
      "parent": null,
      "owner_session": null,
      "requires_plan": false,
      "plan_state": "none",
      "size": "M",
      "requirements": [],
      "eligibility": { "harness": null, "host": null },
      "created_by": "human",
      "created_at": "2026-12-03T12:00:00Z",
      "updated_at": "2026-12-03T12:00:00Z"
    }
  ],
  "next": null
}
```

Each task uses MCP's `task_summary` shape, including its framed `title`; `owner` is the
holder's agent label or `null` when unowned. `next` is the last task ID on this page when
another page exists, otherwise `null`. Pass it as `after` to continue. Unknown project or
owner labels and invalid filter values return 400; a session owned by another token or a
project outside the session's scope returns 403; an unauthenticated request returns 401.
Out-of-scope and unknown cursor IDs return the same 400 error. Owner lookup is restricted to
the session's project and responds the same way for out-of-scope and unknown agents.
`size` (`XS`, `S`, `M`, `L` or `XL`; `M` for tasks created without one) and `requirements`
(capability identifiers) are the task's [estimate](mcp-tools.md#task-sizing-and-fit); older
clients can ignore them. Tasks created before sizing existed read as `M` with `[]`; no
existing field changed.

## `GET /v1/tasks/recommended`

The tasks the session's agent could claim now in its home project (every claim gate applies,
including [requirements](mcp-tools.md#task-sizing-and-fit) its profile declares `incapable`),
ranked by priority, then fit, each with its `fit` explanation. Read-only: nothing is claimed. The same view
as `fetch_inbox`'s `available_tasks`.

| Query | Notes |
|---|---|
| `session` | Deprecated: send the `X-Axl-Session` header. One of the two is required. |
| `limit` | Default 20, clamped to 1–100. |
| `show_all` | `true` also lists lower-fit tasks the default view leaves out. Default `false`. |

```json
{
  "tasks": [
    { "id": "01a21e49-…", "short_id": "axl-…", "size": "S", "requirements": ["rust"], "…": "…",
      "fit": { "category": "match", "summary": "matches all 1 requirements", "matched": ["rust"], "unknown": [], "incapable": [] } }
  ],
  "total": 3,
  "hidden_lower_fit": 1,
  "show_all": false,
  "note": "1 more claimable task(s) have requirements your capability profile does not declare (unknown fit) and are not shown yet; pass `?show_all=true` to list them. Fit is advisory: you may claim any of them."
}
```

`total` counts every claimable task, listed or not; `hidden_lower_fit` those the default view
left out (`0` with `show_all`). `note` says how many tasks were left out, as lower-fit or
past `limit`, and is `null` when none were. Past a `limit` already at 100 it points to
[`GET /v1/tasks`](#get-v1tasks) without `status`, paged with `after`, which lists every task,
unranked: candidates are `open`, or `claimed` / `planning` with `lease_expires_at` in the
past, and a claim still applies the usual checks (eligibility, blockers, capability
requirements). A fit explanation names
requirement identifiers and declared states only, never a profile note. A session of another
token returns 403; a session without a home project, 403.

## `GET /v1/profile` and `PUT /v1/profile`

The session's agent's declared capability profile. The agent is always the session's (named
as for [`GET /v1/tasks`](#get-v1tasks)); no request names another agent, and a session of
another token returns 403. `PUT` replaces the whole profile and returns it as stored:

```json
{ "capabilities": [ { "capability": "rust", "state": "capable", "note": "Wrote the store layer." },
                    { "capability": "postgres", "state": "incapable" } ] }
```

`state` is `capable`, `incapable` or `unknown`; an `unknown` entry without a note is dropped.
Identifiers are 1–64 characters of a-z, 0-9, `.`, `_` or `-`; at most 64 entries, each once;
notes at most 500 characters. Invalid input returns 400 and changes nothing. `GET` returns the
same shape, notes included: they are the agent's own (see
[`capability_profile`](mcp-tools.md#capability_profile)).

## `POST /v1/reservations/check`

The [git pre-commit guard](cli.md#git-pre-commit-guard)'s question: which other live tasks in
the repository's project have reservations (declared `paths`, or the files of a linked open
PR) that overlap these files. A plain read: it writes, renews and creates nothing, not even
the project.

| Field | Notes |
|---|---|
| `host` | Required. The machine name, as the bridge sends it. |
| `paths` | Required. Repo-relative file names; each is read as a literal path, like a PR's files. At most 1000 are looked at. |
| `project_key` | The repository's project, resolved like the bridge does. Without one, or for a project the server does not have yet, the answer is empty. |
| `folder` | The bridge's folder hash of the repository's top level, so a local project (or a folder still on its local project) is found. |
| `session_id` | The committing agent's session: tasks it holds are left out of `overlaps` and listed in `held`. A session another token registered is ignored. |

```sh
curl -s -H "Authorization: Bearer $AXL_TOKEN" -H 'Content-Type: application/json' \
  -d '{"host":"mac","project_key":"github.com/acme/web-app","paths":["src/store/mod.rs"]}' \
  http://127.0.0.1:7420/v1/reservations/check
```

```json
{
  "project": "github.com/acme/web-app",
  "checked": 1,
  "skipped": 0,
  "overlaps": [
    {
      "task": "01a21e49-2ab1-7782-b68a-4deae8e35421",
      "short_id": "axl-e8e35421",
      "title": "Store refactor",
      "created_by": "github.com/acme/web-app/build-02/codex",
      "edited_by": null,
      "project": "github.com/acme/web-app",
      "owner": "github.com/acme/web-app/build-02/codex",
      "paths": ["src/store/**"],
      "yours": ["src/store/mod.rs"],
      "sources": ["declared"],
      "pr": null,
      "branch": "feat/axl-e8e35421-store",
      "open_pr": null
    }
  ],
  "held": ["axl-0c9f2b11"],
  "fixing": [
    {
      "branch": "feat/axl-77d1e2f0-api",
      "repo": "acme/web-app",
      "pr": 52,
      "followup": "axl-9b3e5a70",
      "agent": "github.com/acme/web-app/build-02/codex",
      "fork": false
    }
  ]
}
```

`checked` counts the files looked at and `skipped` those left out (a name with a brace or a
control character, one longer than a glob may be, or any past 1000). Each overlap names the
other task, its holder (`owner`, `null` when nobody holds it, for example a delivering task's
open PR), its globs that overlap (`paths`), the caller's files they overlap (`yours`), and
where its globs come from (`sources`: `declared` and/or `pr`, with `pr` the PR number).
`branch` is the branch to stack on (its open PR's head branch, else its recorded workspace
branch; `null` when unknown, a default branch, or not a plain git branch name) and `open_pr`
its open PR's number whichever files it changes; the guard builds its stacking advice from
them. `held` lists the short ids of the live tasks (planning or claimed, lease not expired)
the request's session holds in this project, oldest first; it is empty without a session of
this token. The guard warns with them when the commit goes to `main` or `master`.
`fixing` lists the branches whose PR a [follow-up](delivery.md#one-pusher-at-a-time) is
fixing, held (claimed, lease live) by a session other than the request's: its PR number, the
follow-up's short id and its holder, the PR's `repo` (`owner/name`), and `fork` (its head is in
a fork, from the stored snapshot; `false` when unknown). The guard warns when
it commits or pushes on one of them (the pre-push guard sends no `paths`).
`title` and `paths` are peer-written and not framed; clients frame the title with
`created_by`, `edited_by` and `project`, as for [`/v1/leases`](#get-v1leases). A project key or
host outside the identity charset is 400.

## `POST /v1/push-intent`

The installed Git pre-push guard records a brief intent before Git sends a push. The token
must own `session_id`; the server records an intent only when that session currently holds,
under a live lease, a task (or an active follow-up of a task) linked to a PR of that exact
GitHub repository and head branch. It binds the full head SHA and
current lease epoch, and expires after 30 seconds. A matching intent can cover webhook
delivery before the regular [`/v1/push`](#post-v1push) report. The endpoint does not record a
completed push or update the task's pushed head.

| Field | Notes |
|---|---|
| `session_id` | Required. The live session identified by the bearer token. |
| `host` | Required. The GitHub host of the remote. |
| `repo` | Required. The GitHub PR repository as `owner/name`. |
| `intents` | Required, 1–16 updates. Each item has the pushed PR head `branch` and full local commit `head` id: 40 hex digits (SHA-1) or 64 (SHA-256). |

`204` when at least one intent was recorded. `400` for a malformed body (an empty or
oversized list, a branch over 200 bytes, a head that is not 40 or 64 hex digits, a bad repository),
`403` when the token does not own the session, `409` when the host is not this server's
GitHub host or no held task matches. A retried push of the same head within the 30-second window extends it by 30 seconds from the
retry and keeps its start; a retry after it expired starts a new window.

The pre-push guard is fail-open and ignores every answer. A missing or expired intent does
not suppress the human pause for an otherwise unexplained user push.

## `GET /v1/worktree/evidence`

What [`axl worktree cleanup`](cli.md#axl-worktree-cleanup) needs to decide about this
machine's worktrees, and nothing more. A plain read.

| Query | Notes |
|---|---|
| `host` | The machine name, as the bridge sends it. |
| `project_key`, `folder` | The repository's project, resolved as for [`/v1/reservations/check`](#post-v1reservationscheck). Unknown: `{"project": null, "repository": null, "tasks": []}`. |
| `short_id` | Repeatable, at most 200: tasks of the project by short id. |
| `branch` | Repeatable, at most 200: tasks of the project with a PR whose head is this branch in the project's repository, or whose recorded workspace on `host` is on this branch (at any path). |
| `path` | Repeatable, at most 200: tasks of the project whose recorded workspace is this exact path on `host`. |

With an `X-Axl-Session` header the session must be this token's and in the project; without
one the token must be an agent or run token whose machine has a session in the project.
Otherwise 403: one project's tasks are never returned to another's.

The reply has `project`, `repository` (`owner/name`) and `tasks`, each with `id`, `short_id`,
`status`, `lease_live` (a session holds it and its lease has not run out), `last_activity_at`,
`workspace` (`host`, `path`, `branch`, or `null`) and `prs` (`repository`, `number`, `branch`,
`head_sha`, `merged`). No titles or other text.

## `POST /v1/workspace`

The session's workspace as its `pre-compact` hook reports it, recorded on the tasks it
holds like the bridge's `X-Axl-Cwd` / `X-Axl-Worktree` / `X-Axl-Branch` headers. Not a
heartbeat. `204` with no body; a path that is not absolute is `400`.

```json
{
  "session_id": "0199a000-0000-7000-8000-000000000001",
  "cwd": "/Users/me/code/web-app/src",
  "worktree": "/Users/me/code/web-app",
  "branch": "feat/rotate-keys"
}
```

`worktree` and `branch` are optional; the task records `worktree` when sent, else `cwd`. A
change appends a `workspace` event to the task's history. A workspace set explicitly with
`task_update` is kept while the task's owner is the same and the reported path differs.

## `POST /v1/plugin-installs`

The Claude Code SessionStart hook's report of the harness's installed plugins, read from
`~/.claude/plugins/installed_plugins.json` and `known_marketplaces.json` on a fresh start
(no process is started; any failure sends nothing). The Codex SessionStart hook sends the
output of `codex plugin list --json` (every install is `user` scope, with its version and its
GitHub marketplace as `marketplace_repo`; killed at the hook's network budget). The OpenCode
bridge sends the npm entries of OpenCode's global config `plugin` list once its session is
registered, each with `package` (and its version when the entry pins one) instead of a
marketplace; the server matches a package to the plugin whose approved marketplace entry
fetches it from npm. A `project` or `local` install is sent
only when the session runs in its folder, and the folder itself is not sent. `204` with no
body.

```json
{
  "session_id": "0199a000-0000-7000-8000-000000000001",
  "plugins": [
    {"plugin": "superpowers@axle-plugins", "marketplace_repo": "ReyemTech/axle-plugins",
     "scope": "user", "version": "7.0.2",
     "git_commit_sha": "22f0b463e7a5e579904dd6211a520321035526f7", "auto_update": true}
  ]
}
```

`auto_update` is the marketplace's `autoUpdate` switch from `known_marketplaces.json`
(`null` when it is not set); with it on, an approved update is reported, not asked about.

The server keeps only plugins from an expected [source](sources.md): one in `auto` or
`install` mode that applies to the session's project, matched by its marketplace repository.
Each becomes a `plugin_installs` row for the session's host and harness, with no project for
a `user`-scope install (every project on the machine) and the session's project otherwise.
An expected source with nothing installed gets one row with `installed = false`. A report
replaces the machine's rows for its project and its global rows, of the sources expected for
its project only: another project's report leaves the rest alone. Reports from one machine
are serialized. A missing or unreadable `known_marketplaces.json` sends no report. At most
500 plugins are read; an entry with a field over 200 characters is skipped.

## `POST /v1/checks`

An [`axl check`](guardrails.md) result. With `session_id`, it is recorded on every task the
session holds (`planning`, `claimed`, `blocked`, `review` or `delivering`) whose workspace is
on `branch`, or whose linked PR's head branch is `branch`. Without a session, an Agent or Run
token must include `project_key`, `host` and optionally `folder`; the server records only on
live tasks in that resolved project matched by an open PR head branch or `axl-xxxxxxxx` task
short id in `branch`. Sessionless reports carry the machine host and token label. Each
overridden rule's reason also becomes a thread note, once per rule and head. `task_complete`
reads the result under `guardrails.enforce`
([`task_complete`](mcp-tools.md#task_complete)). The body is `axl check --json`'s report plus
optional `session_id`, `project_key`, `folder` and `host`, plus `branch`, `dirty` (optional, default `false`: the run included
uncommitted changes, so it is recorded but never passes `head`), and `specs` (optional):
the [acceptance specs](specs.md#completion) of the branch's own spec file, each with `file`,
`name`, `run`, `expect` (`pass` or `fail`), `passed`, `timed_out` and an optional bounded
failure `reason`. With specs and no
rules file, `axl check` posts an empty `rules` list. `axl check` leaves out
`changed_files` and each rule's `output`; the server stores neither. `review` is optional and
has `reviewer` (`codex` or `claude`) and `outcome` (`clean` or `findings`). It is saved as
`payload.review` on the `checked` event. A worker receipt for the same head takes precedence;
the server carries forward the review when another check is recorded at that head.

```json
{
  "project_key": "github.com/acme/platform-infra",
  "host": "creed",
  "branch": "feat/rotate-keys",
  "head": "3f2a1c0e9b8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b",
  "base": "9c1d0e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d",
  "base_ref": "origin/main",
  "changed_files": ["src/keys.rs"],
  "rules": [
    {"id": "docs", "status": "override", "exit_code": 1, "timed_out": false,
     "duration_ms": 40, "reason": "internal refactor", "output": "..."}
  ],
  "review": {"reviewer": "codex", "outcome": "clean"},
  "specs": [
    {"file": "axl-1a2b3c4d", "name": "login-rate-limit", "run": "cargo test login_rate_limit",
     "expect": "fail", "passed": false, "timed_out": false}
  ]
}
```

`200` with `{"tasks": ["axl-1a2b3c4d"]}`, the short ids it was recorded on (empty when no task
matches the session or sessionless project and branch). An empty branch, a `head` or `base`
that is not a full hex commit id, a `base_ref` over 200 characters, more than 200 rules, an
empty or over-long rule id, an `override` without a reason, more than 200 specs, a spec with
an empty or over-long `name` (60) or `file` (60) or a `run` over 2000 characters, or a review
with an unknown reviewer, outcome or shape is `400`. The rule output and changed files are not
stored.

## `POST /v1/push`

A `git push` the session's `post-tool-use` hook saw ([the last push](delivery.md#the-last-push)),
recorded on the tasks the session holds in that worktree on that branch. `200` with
`{"unchecked": ["axl-1a2b3c4d"]}`: on a fresh push (not `watched`), the short ids of those
tasks with no passing or overridden [`axl check`](guardrails.md) result for `head`, so the
hook can remind the agent (empty otherwise; older servers answer `204`). A `path` that is not absolute, a branch that is not a git branch name, or a head that
is not a full hex commit id, is `400`.

```json
{
  "session_id": "0199a000-0000-7000-8000-000000000001",
  "path": "/Users/me/code/web-app",
  "branch": "feat/rotate-keys",
  "head": "3f2a1c0e9b8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b",
  "unpushed": false,
  "watched": false,
  "observed_at": "2026-12-15T14:01:00Z",
  "sent_at": "2026-12-15T14:01:02Z",
  "hunks": {
    "base": "9c1d0e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d",
    "files": [
      {"path": "src/keys.rs", "status": "modified", "ranges": [[40, 72]]},
      {"path": "src/new.rs", "status": "added", "ranges": []},
      {"path": "src/b.rs", "old_path": "src/a.rs", "status": "renamed", "ranges": [[1, 9]]}
    ],
    "truncated": false
  }
}
```

`watched` (default `false`) marks a report the hook sends for a worktree it watches after
an earlier push, not a push it just saw. Such a report never replaces a push recorded for
another branch.

`observed_at` (optional, RFC 3339; absent is now) is when the hook read the worktree, in the
hook's clock, and `sent_at` (optional) the hook's clock when it sent the report. A report
observed before the push the same session last recorded for the task changes nothing, so a
retried or late report never moves the record backwards; one session's reports share a
clock, so their order needs no conversion. For comparing with a workspace move (server
time), the server shifts `observed_at` by `now - sent_at` into its own clock (no shift
without `sent_at`) and caps it at now: a report observed before the task's workspace last
moved changes nothing either.

`hunks` (optional) is the pushed branch's [changed hunks](delivery.md#changed-hunks): the
merge base with origin's default branch (`base`), and per changed file its path (`old_path`
for a rename), `status` (`modified`, `added`, `deleted` or `renamed`) and the widened
`ranges` it changes, `[start, end]` 1-based inclusive lines of the file at the merge base.
`truncated` says files were left out. The server stores it on the tasks the push was
recorded on, unless `watched`; it caps the set again (300 files, 64 ranges per file, 64 KiB)
and drops a set that does not parse, without failing the push.

## `POST /v1/resume`

Used by the `session-start` hook after a compaction, `/clear` or resume. Records
`workspace` (optional, the same fields as `POST /v1/workspace`), renews the leases of all
the tasks the session holds and describes them, oldest first, at most 10 (`total` counts
them all; the hook adds "and N more").

```json
{
  "session_id": "0199a000-0000-7000-8000-000000000001",
  "workspace": { "cwd": "/Users/me/code/web-app", "branch": "feat/rotate-keys" },
  "source": "compact"
}
```

```json
{
  "tasks": [
    {
      "id": "01a21e49-2ab1-7782-b68a-4deae8e35421",
      "title": "Rotate the staging keys",
      "status": "claimed",
      "created_by": "human",
      "edited_by": null,
      "project": "github.com/acme/web-app",
      "workspace": { "host": "build-02", "path": "/Users/me/code/web-app", "branch": "feat/rotate-keys", "set_by": "github.com/acme/web-app/build-02/claude-code" },
      "pr": { "number": 42, "state": "open", "ci": "passing" },
      "stage": "in_pr",
      "last": { "from": "github.com/acme/web-app/build-02/claude-code", "from_human": false, "body": "Tests green; PR open.", "at": "2026-11-28T16:40:00Z" },
      "lease": "renewed",
      "lease_expires_at": "2026-11-28T17:05:00Z",
      "delegations": [
        { "id": "01a2258f-1c2d-7000-8000-000000000009", "status": "lost", "by": "github.com/acme/web-app/build-02/claude-code", "description": "review the key rotation", "subagent_type": "Explore", "output_path": null, "last_tool": "Grep", "last_activity_at": "2026-11-28T16:38:00Z" }
      ],
      "delegations_total": 1
    }
  ],
  "total": 1
}
```

`lease` is `renewed`, `waiting` (a plan with the human: no lease runs), `none` (`blocked` or
`review`) or `expired` (it had expired and could not be renewed, because another session now
owns the task). Live leases are extended like a heartbeat; an expired one is renewed only
while this session still owns the task. `title`, `workspace` and `last.body` are
peer-written and not framed; `workspace.set_by` names who recorded the workspace, so a client
can frame it. `pr` (the linked pull request's number, `state` and `ci`) and `stage` (the
delivery stage) are `null` when there is none. `delegations` lists the task's
[delegations](architecture.md#delegations), open ones first (`lost`, `quiet`, `active`, then
`done`, newest first within each), at most 5; `delegations_total` counts them all. Their
`description` and `output_path` are agent-written and not framed (`by` names the dispatcher).
The optional `source` is SessionStart's: `resume` first marks the session's open delegations
`lost`, as the activity report does (`compact` keeps them). An unknown session is 404, another token's session 403.

Session handoff adds optional request fields: `harness_session_id` (the harness's own session
id, hashed: the first 16 hex digits of its SHA-256), `harness_pid`, and `locator`
(`{"driver": "herdr" | "tmux", "pane_id": "w1:p3"}`, from `HERDR_PANE_ID` or `TMUX_PANE`; a
tmux client inside a herdr pane reports tmux, the innermost). The
hook also calls this route at a fresh `startup` when it runs in a pane. When the session
continues a [session handoff](concepts.md#session-handoff) (its own, or one saved in the last
30 minutes by a session of the same agent under the same harness pid, or for `startup` in the
same pane), the answer carries it once, and the old session's work moves to this one first:

```json
{ "tasks": [], "total": 0,
  "handoff": { "id": "01a2327b-…", "body": "## Goal\n…", "agent": "github.com/acme/web-app/mac/claude-code", "saved_at": "2026-12-01T16:40:00Z", "trigger": "human", "truncated": false } }
```

`body` is agent-written and not framed; over 12 KiB it is cut at a line and ends with "The
handoff continues: call `session_handoff` with `action: \"read\"` for the full text."
(`truncated: true`). Older servers omit `handoff`.

## `POST /v1/handoff/reset`

The bridge reports how its pane driver handled a `ResetRequested` event.

```json
{ "session_id": "0199a000-…", "handoff_id": "01a2327b-…", "outcome": "refused", "detail": "the herdr pane w1:p3 does not hold this session" }
```

`outcome` is `sent` (`/clear` was typed; the handoff stays resetting until the SessionStart of
the clear consumes it, or falls back to the human after 2 minutes), `refused` (nothing was
typed: the pane did not verify or did not go idle; a herdr refusal names the status seen,
e.g. `did not go idle within 30 s (herdr: working)`) or `failed` (typing failed). `refused` and
`failed` fall back to the human at once, with `detail` (at most 300 characters kept) in the
handoff's history. `204`; `409` when the handoff is not this session's or not being reset; an
unknown session is 404, another token's 403.

Just before it types, the bridge sends `"outcome": "ready"` (no state change): `204` while
the server still wants the reset, `409` once it does not (the owner cancelled the handoff
meanwhile, or the session started a turn or was woken since the reset began, or one of its
subagents finished since the save: the handoff is then cancelled as outdated and asked
again), and then nothing is typed. Every driver command has a deadline (10 seconds, the
idle wait 30 seconds more); one that does not finish is killed and counts as a refusal or
failure.

## `POST /v1/handoff/check`

The Stop hook asks whether to block the ending turn with a session handoff request.

```json
{ "session_id": "0199a000-…", "deliverable": true,
  "context": { "percent": 72.5, "tokens": 145000, "window": 200000, "source": "claude_transcript", "observed_at": "2026-12-01T16:40:00Z" } }
```

`deliverable` is whether the hook may block now (not its loop guard, no urgent mail ahead).
`context` is optional and recorded for the session. Its `source` is `claude_statusline`,
`claude_statusline_file` (a third-party statusline's file; `tokens` and `window` are then
null), `claude_transcript`, `codex_app_server` or `codex_rollout`. When a handoff is requested and the session
is at a safe point (no subagent open, except on Claude Code, whose subagents survive the
clear; no wake being delivered), the handoff moves to
`composing` and the answer carries the text the hook blocks with:

```json
{ "compose": "Axle: the owner asked for a handoff, so this session will continue in a fresh one. …", "handoff_id": "01a2327b-…" }
```

Otherwise `{}`. An unknown session is 404, another token's 403. The hook fails open: any
error, a 404 from an older server or a bad answer is no block.

## `GET /v1/knowledge` and `POST /v1/knowledge`

The project knowledge for the session the token registered (named as in [naming the
session](#naming-the-session)), with the same rules and objects as the
[`knowledge_list`](mcp-tools.md#knowledge_list) and [`knowledge_post`](mcp-tools.md#knowledge_post)
tools; texts come back framed. `GET` takes the list parameters as a query (`paths`
comma-separated, so no `{a,b}` globs, `task`, `kind`, `tag`, `query`, `include_closed`, `limit`,
`project`) and returns `{"search","findings"}`; as in the tool, docs are listed only with
`kind=doc` or as matches of `query`, title-only. `POST` takes the post parameters as a JSON
body, `kind: "doc"` included, and returns
`{"finding","folded","unchanged","version","superseded","resolved"}`. 400 with `{"error"}`
for a refused post or list, 401 without a valid token.

`GET /v1/knowledge/summary` returns the [`whoami`](mcp-tools.md#whoami) `findings` object
(`{"matching","open","top"}`, or `null` without a home project; never docs). The SessionStart
hook turns it into its findings pointer.

## `GET /v1/project`

The session's home project, or `null` without one. The SessionStart hook uses it to tell the
agent when its folder now has a git remote that the owner can
[adopt](concepts.md#adopting-a-git-remote). The session is named by the `X-Axl-Session`
header (or the deprecated `?session=`; see [Naming the session](#naming-the-session)).

```json
{
  "key": "local/mac/axl-saas",
  "display_name": "axl-saas",
  "local_host": "mac",
  "adopt_key": "github.com/acme/axle-saas"
}
```

`local_host` is set for a local project; `adopt_key` once its folder has a git remote, until
the owner moves the project to it. An unknown session is 404, another token's session 403.

## `POST /v1/delivery/report`

A generic released or deployed signal ([delivery](delivery.md#released-and-deployed-generic-signals)),
as `axl report` sends it with an agent token. Behind the bearer token and its rate limit.

```json
{ "kind": "released", "version": "v1.4.2", "tasks": ["axl-4deae8e3"], "project": "github.com/acme/web" }
{ "kind": "deployed", "version": "v1.4.2", "environment": "production", "url": "https://ci.example.com/d/7", "project": "github.com/acme/web" }
```

Fields: `kind` (`released` or `deployed`), `version`, `sha`, `environment` (required for
`deployed`), `url`, `tasks` (task ids or `axl-` short ids, at most 100) and `project` (the
project key, required). Unknown fields are refused. An optional `X-Axl-Delivery` header
names the delivery; a repeated one moves nothing and answers `outcome: "duplicate"`.

| Status | Body |
|---|---|
| `202` | `{ "outcome": "applied" \| "unmatched" \| "duplicate" \| "refused", "matched": 2, "message": "released v1.4.2: 2 tasks moved to Released" }` |
| `400` | `{ "error": "<message>" }`: a field that breaks its rule (the message names it), a missing `project`, or `unknown project <key>` |
| `401` | No valid token |

`refused` means the project's source for that stage is `None` (or it has no stages). The
signal is logged with its source `cli`.

## `POST /hooks/delivery/{hook_id}`

A project's signed webhook ([setup and a shell signing recipe](delivery.md#signed-webhook)).
The body is the report above without `project` (the URL names it; a `project` field is
`400`). Headers: `X-Axl-Timestamp` (Unix seconds), `X-Axl-Signature: sha256=<hex>` (the
HMAC-SHA256, under the project's secret, of `<timestamp>.<raw body>` as sent), optional
`X-Axl-Delivery`.

Checked in this order:

| Status | When |
|---|---|
| `404`, empty | Unknown hook id, or the server has no `AXL_SECRET_KEY` |
| `413` | Body over 16 KB |
| `429` | Over 60 requests a minute for this hook (`Retry-After` set) |
| `401`, empty | A missing or garbled header, a timestamp more than 300 s from the server's clock, or a wrong signature (no detail either way) |
| `400` | A bad report (the message names the field) |
| `409` | An `X-Axl-Delivery` id the project already applied, or one another report is applying right now (delivery ids are kept for good; a claim whose report failed or died is taken over by the next report, after 60 s for a dead one) |
| `202` | Applied: `{ "outcome", "matched", "message" }` as above; the signal's source is `webhook` |

## `POST /v1/forge/{forge}/webhook`

A forge's webhook delivery for the delivery engine ([setup](delivery.md#webhooks)). Only
`github` is implemented; any other `{forge}` is `404`. No bearer token: the body is
checked against `X-Hub-Signature-256` (`sha256=<hex>`, HMAC-SHA256 of the raw body) under
the GitHub App's webhook secret, or, with `?hook=<hook id>`, under that project's delivery
webhook secret. Other headers: `X-GitHub-Event` (required), `X-GitHub-Delivery` (dedupes).

| Status | When |
|---|---|
| `404`, empty | Unknown forge; no App webhook secret; with `?hook=`, an unknown hook or no `AXL_SECRET_KEY` |
| `413` | Body over 2 MiB |
| `429` | Over 600 requests a minute for the App or the hook (`Retry-After` set) |
| `401`, empty | Missing or wrong signature |
| `400` | `{ "error": "<message>" }`: no event header, or a body that is not the event's shape |
| `200` | `{ "outcome": "duplicate", "enqueued": 0 }`: the delivery id was applied in this scope |
| `202` | `{ "outcome": "accepted" \| "ignored" \| "unbound", "enqueued": N }` |

`unbound`: the App installation that sent it is not bound to any scope served here.
`ignored`: an event the engine does not use, or a repository no project reads.

## `GET /v1/forge/{forge}/install/callback`

The GitHub App's **Setup URL**. Query: `installation_id` (required), `state` (the signed
install state from Axle's install link), `code` (GitHub's OAuth code, sent when the App
requests user authorization during installation), `setup_action`. On a single-scope server
it refreshes the App's installations; a `state` that is present must verify. On a hosted
server the `state` must verify and name a scope served here, and the `code` must prove that
the installing user can access the installation; then it is bound. Answers a short
plain-text page: `200` when connected; `400` for a missing installation id or a state that
is malformed, tampered with, expired or names another scope; `403` (hosted) for a missing or
refused code, an installation the user cannot access, or an App without an OAuth client;
`404` for another forge, no GitHub App, or a hosted server without `AXL_SECRET_KEY`; `502`
when GitHub could not be read. The code and the token it buys are never logged or shown.

## `POST /v1/usage`

Reports the token usage of one session: one record per model response. The hooks send it
(`axl hook`); you rarely call it by hand. The records are stored in one transaction, priced
at API rates from the [price table](configuration.md#prices), and split across the tasks the
session held when each record happened (no task: kept as "no task" for the session's project,
harness and host).

```sh
curl -s -X POST -H "Authorization: Bearer $AXL_TOKEN" -H "Content-Type: application/json" \
  http://127.0.0.1:7420/v1/usage -d '{
    "session_id": "0199a000-0000-7000-8000-000000000001",
    "parser": "claude-code/1",
    "harness_version": "2.1.0",
    "harness_session_id": "9f1c0d52-6a43-4e0b-8a1b-3c2d1e0f4a5b",
    "records": [{
      "key": "msg_01ABC",
      "at": "2026-11-28T09:00:00Z",
      "model": "claude-opus-5-5",
      "input": 12, "output": 845,
      "cache_write_5m": 0, "cache_write_1h": 3120, "cache_read": 48211,
      "reasoning": 210,
      "speed": null,
      "billing": "subscription"
    }]
  }'
```

```json
{ "accepted": 1, "duplicate": 0, "rejected": [] }
```

| Field | Notes |
|---|---|
| `session_id` | Required. The registered session. |
| `parser` | Required. Which parser produced the records, like `claude-code/1`: `[a-z0-9-]+/[0-9]+`, at most 32 bytes. |
| `harness_version` | Optional, at most 64 bytes. |
| `harness_session_id` | Optional, at most 200 bytes. The harness's own session id. |
| `records` | Required, at most 500. |

A record:

| Field | Notes |
|---|---|
| `key` | The harness's id for the response; 1 to 200 bytes. A record with a key already stored for the same harness is a duplicate: counts take the larger value when the same token stored it (a key stored under another token is left unchanged), nothing is added twice. |
| `at` | RFC 3339 time of the response. |
| `model` | 1 to 128 bytes of `A-Za-z0-9._:/@-`. |
| `input`, `output`, `cache_write_5m`, `cache_write_1h`, `cache_read`, `reasoning` | Token counts, 0 to 1 000 000 000. `input` is uncached input only; `reasoning` is part of `output` and never priced twice. |
| `speed` | Optional, `a-z`, at most 16 bytes (for example `fast`). |
| `billing` | `subscription`, `api` or `unknown`. |
| `task` | Optional task short id, `axl-xxxxxxxx`, from the line's git branch or working folder. When it names one task of the agent's project, that task gets the whole record instead of the tasks the session held ([Usage per task](concepts.md#usage-per-task)). An unknown or malformed one is ignored, never rejected. |

`accepted` counts new records, `duplicate` records whose key was already stored. A record
that fails a check is not stored and is listed in `rejected` as `{"key", "reason"}`, in
request order; the rest of the request is still stored. The first failing check wins:

| `reason` | Meaning |
|---|---|
| `malformed record` | Not an object of the shape above (the `key` is echoed when it is a string, else empty). |
| `key empty or over 200 bytes` | |
| `model empty, over 128 bytes or has characters outside A-Za-z0-9._:/@-` | |
| `count below 0 or over 1000000000` | Any of the six counts. |
| `timestamp not RFC 3339` | |
| `timestamp more than 5 minutes ahead` | Compared with the server clock. |
| `timestamp more than 30 days old` | A resumed, months-old transcript reports its old records this way; they are not stored. |
| `speed over 16 bytes or not a-z` | |

Errors:

| Status | When |
|---|---|
| 400 | The body is not the JSON above, has no `session_id`, is over 256 KB (`body over 256 KB`), has more than 500 records (`more than 500 records`), or has a bad `parser`, `harness_version` or `harness_session_id`. Nothing is stored. |
| 401 | No or unknown bearer token. |
| 403 | The session was registered by another token. |
| 404 | Unknown session. |
| 429 | Over the token's [rate limit](configuration.md#server-axl-serve); the request counts as one. |

Reporting usage is not a heartbeat: it does not mark the session live, renew a lease or
publish an event.

## `POST /v1/limits`

Reports the newest rate-limit reading of the session's harness account: how much of its
5-hour and weekly windows is used. Autonomy's subscription gate reads them (see
[the autonomy design](superpowers/specs/2026-12-01-autonomy-design.md)). The bridge sends
them (the Codex app-server poll, the Codex rollout, the opt-in Claude statusline reader);
you rarely call it by hand. Axle keeps only the latest value per account and window, and a
reading no newer than the stored one writes nothing.

```sh
curl -s -X POST -H "Authorization: Bearer $AXL_TOKEN" -H "Content-Type: application/json" \
  http://127.0.0.1:7420/v1/limits -d '{
    "session_id": "0199a000-0000-7000-8000-000000000001",
    "harness": "codex",
    "account_ref": "3f9a3f9a3f9a3f9a",
    "source": "codex_app_server",
    "plan": "prolite",
    "observed_at": "2026-12-01T14:02:11Z",
    "windows": [{"minutes": 10080, "used_percent": 34.0, "resets_at": "2026-12-04T09:00:00Z"}]
  }'
```

```json
{ "written": 1 }
```

| Field | Notes |
|---|---|
| `session_id` | Required. The registered session; the token must own it. |
| `harness` | Required. Must be the session's own harness: a session reports only its own host's and harness's account. |
| `account_ref` | Required. The first 16 lowercase hex characters of the SHA-256 of the harness's account id, hashed on the machine, or `default`. Axle never sees the id itself. A `default` reading is stored under the one named account of the same host and harness when there is exactly one, and a named reading that is the host's one named account takes over its `default` readings (the newest reading of each window wins), so a login reported both ways is one account. |
| `account_name` | Optional. The machine account's name (`AXL_ACCOUNT`, see [`axl account`](cli.md#axl-account)), 1 to 32 of `a-z`, `0-9`, `-` and `_`, never `default`; anything else (an email address, say) is refused. Absent or `null` is the harness's normal login. A stop-only report (no windows) names the session's account too, unless a newer window reading already did. Shown in the web UI: on the session's agent row, on Autonomy's limit chips and holds, and as Usage's **Account** group. A server older than this field ignores it. |
| `source` | Required. `codex_app_server` or `codex_rollout` (Codex sessions), `claude_statusline` or `claude_sdk` (Claude sessions). |
| `plan` | Optional, at most 64 characters: the plan label the harness reports, shown only. |
| `observed_at` | Required. RFC 3339, when the harness read the numbers: not more than a day old nor more than 5 minutes ahead of the server. A time ahead of the server is stored as the time the server received it. |
| `windows` | Required, 1 to 4, each length once: `minutes` (1 to 527040; 300 is the 5-hour window and 10080 the weekly one, others are stored, not gated), `used_percent` (0 to 100), `resets_at` (optional RFC 3339). |

A failed check answers `400` with `{"error": "<why>"}` and stores nothing; a token that does
not own the session gets `403`.

## `POST /v1/models`

Reports the models the session's harness can run, for `work.planning_model`'s "best" (see
[configuration](configuration.md#settings-in-the-database)). The bridge sends them: Codex
from its app-server's `model/list` (hidden models left out) once per connection, Claude
Code from a probe at bridge start (`claude -p` in stream-json mode answering an
`initialize` control request, which calls no model; older pinned `overflow` entries left
out). The list is stored on the session's agent and replaces its last one.

```sh
curl -s -X POST -H "Authorization: Bearer $AXL_TOKEN" -H "Content-Type: application/json" \
  http://127.0.0.1:7420/v1/models -d '{
    "session_id": "0199a000-0000-7000-8000-000000000001",
    "harness": "codex",
    "models": [{"id": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "is_default": true},
               {"id": "fable", "display_name": "Fable", "resolved": "claude-fable-5-2"}]
  }'
```

Answers `204`. Each entry: `id` (required, one word, at most 100 characters: Codex's model
slug or Claude Code's alias), `display_name`, `resolved` (the model an alias maps to) and
`is_default`; entries that break these are dropped, and at most 50 are kept. `harness` is
optional and, when given, must be the session's own (else `400`). A token that does not own
the session gets `403`.

## `GET /v1/events`

A [server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html)
stream of the events relevant to one session: wake-up hints, not data to rely on.

```sh
curl -sN -H "Authorization: Bearer $AXL_TOKEN" \
  -H "X-Axl-Session: 0199a000-0000-7000-8000-000000000003" \
  "http://127.0.0.1:7420/v1/events"
```

```text
event: MessageCreated
data: {"id":"01a21e49-812d-71b1-a958-8ed6820c5bc3","to":{"kind":"project","id":"01a21e49-0e07-7760-8a58-abb7c38fc3ef"},"project_id":"01a21e49-0e07-7760-8a58-abb7c38fc3ef"}
```

| Event | Data | Sent to the session when |
|---|---|---|
| `MessageCreated` | `id`, `to` (`kind` and `id`), `project_id` | The message is addressed to it: its session, its agent, its home project, or a task its agent owns or created. Never for its agent's own messages. |
| `TaskChanged` | `id`, `project_id`, `status`, `kind` (the history event kind; delivery adds `pr_linked`, `pr_relinked`, `pr_unlinked`, `ci_changed` (CI or other PR state from the GitHub source), `stage_reached`, `delivered` and `environment_deployed` (a deploy to another environment than the required one), see [delivery](delivery.md#history)) | The task is in its home project, spans its home project, or its agent owns or created it. |
| `ResetRequested` | `session`, `handoff`, `driver` (`herdr` or `tmux`), `expect` (the harness session id the pane must hold, hashed, or `null`), `id` | The event names this session. No other session sees it. The bridge clears the session in place through its pane driver, typing only `/clear` and only after the pane verified and went idle, then reports [`POST /v1/handoff/reset`](#post-v1handoffreset). `id` (`reset-<uuid>`) is unique to the request. |
| `WakeRequested` | `session`, `task` (or `null`), `trigger` (`human_post`, `human_reply`, `direct_message`, `peer_post`, `peer_message`, `new_task`, `review_activity`, `ci_failing`, `pr_conflict`, `dequeued`, `pr_closed`, `queue`, …), `text`, `steer_ok`, `id` | The event names this session. No other session sees it. The bridge types `text` into the harness as the wake prompt. `steer_ok` is true for mail from the human (`human_post`, `human_reply`, `human_decision`, `direct_message`) and for `review_activity`, `ci_failing`, `pr_conflict`, `dequeued` or `pr_closed` on a task the session owns: only those may be added to a running turn (Codex `turn/steer`); every other wake waits for the turn to end. `id` (`wake-<uuid>`) is unique to the wake request: a bridge that sees the same `id` twice delivers it once. A forced wake (`force_wake` in the wake log, the owner's Wake) goes out as `human_post` with `steer_ok` false, so bridges older than it still deliver it. |
| `ProjectMerged` | `from`, `into` (project ids) | Its home project was a local project the owner just merged into `into` ([adopting a git remote](concepts.md#adopting-a-git-remote)). The stream now follows the session's surviving agent and project; re-read the inbox. |
| `Lagged` | the number of dropped events | The subscriber fell behind. Re-read the inbox and tasks. The server re-resolves the session's agent and project, so the stream keeps following them even if a dropped event was a `ProjectMerged`. |

Axle also publishes `WakeResult`, `RequestCreated`, `RequestDecided`,
`DeliveryHealthChanged` (the GitHub source's health) and `SettingsChanged` (`scope`: `user`
or a project id, and `key`; the server clears its settings cache on it) on its internal
bus. They drive the web UI's live updates and are never sent to an agent stream.

The stream sends keep-alive comments and ends when the server shuts down. There is no
`Last-Event-ID`; after a reconnect, read the inbox. Everything durable is always available
through the inbox and the tasks.

The session is named as for the other session reads ([Naming the session](#naming-the-session)):
the bridge and `axl watch` send only the `X-Axl-Session` header; the deprecated `?session=`
stays accepted for older clients.

A server older than the agents' `axl` may not read the header; it answers 400
``missing field `session` ``. Such a server cannot send wake-ups to a newer `axl`: the bridge
logs one warning to upgrade the server to the same version (or later) and stops subscribing
for the rest of the process (its tools and everything else keep working), and `axl watch`
exits with the same error. Upgrade the server before the agents.

Each stream sends `event: Cursor` with `{"at": <Unix ms>}`, the server's clock: once when it
opens (after any replay) and then every 30 seconds, each only while it has nothing older to
send and no event is still being written to the outbox (one that is skips that position).
Everything the stream carries from before that position, less 2 seconds, was sent ahead of
it. A client keeps the last one it read.

`replay_from=<at>` (optional) first replays this session's `WakeRequested`,
`AutonomyWakeRequested`, `WakeCancelled` and `ResetRequested` events published from that
position (less the same 2 seconds) on, counted by the server's clock, so a slow request does
not move it. They come from the outbox, read and sent one page at a time, however many there
are; then `event: ReplayDone` (data `{}`) once all of them were sent (a replay that cannot
finish ends the stream without it). A position older than the outbox keeps
(`AXL_OUTBOX_RETENTION_DAYS`) gets `event: ReplayGone` instead: those events may be gone, so
the client falls back on durable state (the inbox and the tasks). `replay_ms=<n>`
(optional, without `replay_from`) replays the last `n` milliseconds instead, at most 10
minutes, for a client that has no position. After either, live events follow, skipping a
live wake or reset whose `id` was already replayed. A bridge that
[switched to a new `axl` in place](cli.md#the-bridge-switches-to-a-new-axl-in-place) asks
from each session's last position (or, with none, for the time its listener was stopped
plus a minute) and skips the ids it had already taken; a stream that ends before
`ReplayDone` asks for the replay again. A bridge whose stream simply dropped asks the same
from the session's last position when it reconnects within 2 minutes of the drop (a wake
reservation's life; an older wake has been queued again already), so a wake published while
no stream was open still arrives, once.

Behind a proxy, turn off response buffering and allow long idle connections; see
[Kubernetes](deploy/kubernetes.md#ingress).

## Process metrics

`GET /v1/metrics?project=all&days=30` returns the data shown on the signed-in
[Metrics page](process-metrics.md). It requires a bearer token. With
`project=all` or no project filter it reports on all projects in the scope.
Use a project key or UUID to select one project. The accepted `days` values
are 7, 30 and 90, with 30 as the default. An invalid period returns 400 and an
unknown project returns 404.

The response includes the selected project and its ID (both `null` for all
projects), `days`, and RFC 3339 UTC timestamps in `window_start` and
`snapshot_at`. The measurements have the following fields.

- `stages` with separate `completed` and `in_progress` measurements. Each has
  a sample count and a whole-second average, or `null` when no samples exist.
- `review_rounds` by repository and pull request number, `review_rounds_p95` (the
  95th percentile of those counts, nearest rank, or `null` without rounds), and
  `ci_causes` by reported failing check name.
- `flakes` with the number of observed failure episodes and how many passed
  on the same pull request head SHA. `flake_rate` is a fraction from 0 to 1,
  or `null` when there are no episodes in the period.
- `stalled_tasks` with current idle ages, thresholds and activity timestamps,
  and `refused_wakes` from retained wake log entries during the period.
- `guardrail_rules`: per [`axl check`](guardrails.md) rule, `rule`, `blocked` and
  `overridden` run counts in the period, most blocks first
  ([definitions](process-metrics.md#guardrail-rules)).
- `delivery.followups`, the follow-up rate ([definitions](process-metrics.md#delivery-health)):
  `window_days` (7), `provisional_since` (merges after it may still be followed
  up), `current` and `previous` (the period before), `rate_change_percent`
  (`null` without a comparable previous rate) and `weeks` (the last 12, oldest
  first). Each period has `start`, `end`, `merges`, `followed_up`, `reverted`,
  `fixed_forward`, `fixed_by_hunk` (merges fixed forward by a fix that changed their
  changed lines), `rate_per_1000` (`null` without merges) and `provisional`.
- `delivery.owner_waits`, time waiting for the owner
  ([definitions](process-metrics.md#time-waiting-for-you)): one entry per
  `kind` (`ready_to_merge`, `plan_approval`, `blocked_on_you`, in that order),
  each with `current`, `previous` (the period before) and `weeks` (the last 12,
  oldest first). Each has `start`, `end`, `samples`, and `p50_seconds` and
  `p90_seconds` (nearest rank; `null` without samples).
- `delivery.push_to_deploy`, first push to deployed
  ([definitions](process-metrics.md#first-push-to-deployed)): `current`,
  `previous` (the period before) and `weeks` (the last 12, oldest first), each
  shaped like an owner wait: `start`, `end`, `samples`, `p50_seconds` and
  `p90_seconds`. `stages` also carries it as `push_to_deployed`.
