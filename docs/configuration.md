# Configuration

Axle is configured with environment variables. The server reads them at start; the bridge
and hooks read theirs each time they start. `axl serve` flags override the matching
variables. In the Docker image, `axl` is the thin client and these commands run in
`axl-server` beside it with the same environment ([Server commands and
`axl-server`](cli.md#server-commands-and-axl-server)).

## Server (`axl serve`)

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | required | Database to use: `sqlite://…` or `postgres://…` (see [below](#database_url)). Also read by `axl migrate` and `axl token`. |
| `AXL_MIGRATE_DATABASE_URL` | unset | Postgres only: the schema owner's URL. When set, migrations run as this role, which then grants the `DATABASE_URL` role what serving needs; the server runs as that role. See [Postgres roles](#postgres-roles). |
| `AXL_DB_POOL_SIZE` | backend default | Maximum connections in the runtime database pool. A positive whole number; in-memory SQLite stays at one connection. |
| `AXL_DB_MIN_CONNECTIONS` | `0` | Connections the runtime pool keeps open even when idle. A whole number, at most `AXL_DB_POOL_SIZE` when that is set; in-memory SQLite stays at one. See [Threads, pool and replicas](#threads-pool-and-replicas). |
| `AXL_DB_IDLE_TIMEOUT_SECS` | `600` | Seconds an idle connection above the minimum stays open before the pool closes it. A positive whole number; in-memory SQLite never closes its one connection. |
| `AXL_WORKER_THREADS` | one per core | Async runtime threads of `axl serve` (other commands ignore it). A positive whole number. Logged at startup and exported as `axl_runtime_worker_threads`. See [Threads, pool and replicas](#threads-pool-and-replicas). |
| `AXL_SQLITE_BUSY_TIMEOUT_SECS` | `5` | Seconds each SQLite connection waits for a busy database before returning an error. A positive whole number. |
| `AXL_BIND` | `127.0.0.1:7420` | Listen address: a socket address such as `0.0.0.0:7420` or `[::1]:7420`, or `localhost:<port>`. `--bind` overrides it. |
| `AXL_ROLE` | `all` | Which parts of the server this process runs; `axl serve --role` overrides it. `web` serves the API, MCP, the UI and the event streams and runs no background work (`api` is an alias of `web`). `worker` runs the background work (behind the leader lease on Postgres) and serves only `/healthz`, `/readyz` and metrics on `AXL_BIND`. `all` does both: by default as a supervisor that runs a `web` and a `worker` child process of the same binary on this machine (`AXL_SUPERVISE`). `/readyz` reports the role when asked for JSON, and `axl status` shows it. See [Process roles](architecture.md#process-roles). A configured metrics listener works in every role. |
| `AXL_UI_AUTH` | `auto` | How the human signs in to the web UI: `auto`, `none`, `secret` or `trusted-header`. See [UI sign-in](#ui-sign-in). |
| `AXL_ADMIN_SECRET` | unset | The UI sign-in secret (also accepted as `X-Axl-Admin-Secret` by the owner-only `/v1/admin/*` routes `axl move` uses), at least 16 characters (surrounding spaces do not count). Ignored when `AXL_UI_AUTH=none`. |
| `AXL_TRUSTED_HEADER` | unset | A request header set by an authenticating proxy (for example `X-Auth-Request-Email`); requests that carry it are signed in. `--trusted-header` overrides it. |
| `AXL_ALLOWED_HOSTS` | none | Extra comma-separated `Host` names the UI answers to when it has no sign-in, ports ignored. `localhost`, `127.0.0.1`, `[::1]` and the bind address are always allowed. |
| `AXL_COOKIE_SECURE` | `false` | Mark the UI session cookie `Secure`. Set it to `true` whenever the UI is served over https. Accepts `true`, `false`, `1`, `0`. |
| `AXL_PUBLIC_URL` | unset | The address clients reach this server at, such as `https://axle.example.com` (scheme and host, no path). Required for `/install.sh`, the **Connect a machine** commands and enrollment when the server is bound beyond loopback; without it they answer 503. On loopback the bind address is used. |
| `AXL_TRUSTED_PROXY_HEADER` | unset | A header your reverse proxy sets to the client IP, such as `X-Forwarded-For`. Its right-most entry (which must parse as an IP) keys the 10-per-minute limit on `/v1/enroll` and `/v1/login/*`. Unset: the socket address is used. |
| `AXL_RATE_LIMIT_PER_SEC` | `20` | Sustained requests per second, per agent token. Must be a positive whole number. |
| `AXL_RATE_LIMIT_BURST` | `100` | Burst size, per agent token. Must be a positive whole number. |
| `AXL_DONE_AUTO_ACK_DAYS` | unset | **Deprecated.** Use the `done.auto_ack_days` setting instead. When set, it is only the built-in default of that setting (used where neither your defaults nor the project set it), capped at 90; the server logs a deprecation line at start. A positive whole number. |
| `AXL_WAKE_MAX_DEPTH` | `2` | Longest chain of work requests: a request raised while working on a request counts one deeper. A request past the limit, or one that would loop back to a project already in its chain, is refused. A positive whole number. |
| `AXL_WAKE_LOG_RETENTION_DAYS` | `30` | Days of wake log (every wake and headless attempt, which the wake caps count) the server keeps. Once an hour, and at start, it deletes older rows in batches. The session caps look back an hour and the daily caps a day, so any value keeps them exact. One check looks further and then sees only this far: autonomy counts its resume prompts since the task's last progress (a session that failed a wake for a task is passed over for it for an hour only). `0` keeps the log forever. A whole number, 0 or more. |
| `AXL_WAKE_HOLD_HOURS` | `24` | Hours a wake for a session that stopped heartbeating (a sleeping laptop) is held. The session gets it on the first wake tick after it heartbeats again; after this many hours from the newest trigger or its last heartbeat, whichever is later, the wake is dropped and logged `refused` with "expired" (see [Sleeping machines](concepts.md)). `0` skips such wakes ("session offline") instead of holding them. A whole number, 0 or more. |
| `AXL_OUTBOX_RETENTION_DAYS` | `30` | Days of event outbox rows to keep. Once an hour, and at start, the server deletes older rows in batches. `0` keeps the outbox forever. A whole number, 0 or more. [Event sinks](extensions.md#event-sinks) read from the outbox, and skip events older than 24 hours anyway. |
| `AXL_SLOW_REQUEST_MS` | `1000` | A web UI request (`/ui…`) that takes at least this many milliseconds writes one `axl: slow ui request` line to the server's log with its profile (see [Slow UI requests](#slow-ui-requests)). `0` turns the line off. A whole number, 0 or more. |
| `AXL_PRICES_FILE` | unset | A TOML file of API prices merged over the built-in table (see [Prices](#prices)). A file that cannot be read or parsed stops the server at start. Blank means unset. |
| `AXL_GITHUB_TOKEN` | unset | A read-only, fine-grained GitHub token for the [GitHub delivery source](delivery.md#github) ([permissions](delivery.md#the-token)). Unset or blank: the source is off unless a GitHub App or a stored token provides a credential ([GitHub credentials](delivery.md#github-credentials)), and projects with delivery stages show "GitHub token missing". Per repository it is the last choice: a GitHub App installation that covers the repository, then a stored read token, come first. It is never logged or returned; the Tokens page shows its last 4 characters only. A new token needs a restart. |
| `AXL_GITHUB_MERGE_TOKEN` | unset | A second fine-grained token, with Contents and Pull requests read and write ([permissions](delivery.md#the-merge-token)), used for **Merge PR**, for posting review requests (`review.request_message`, and the token `review.request_as = pat` posts with) and the review-cap note on PRs ([review rounds](delivery.md#review-rounds-and-findings)), and, when `delivery.retarget_stacked` is on, retargeting stacked child PRs after their parent merges, and, when `delivery.register_stacks` is on, registering stacked PRs as GitHub stacks ([stacked pull requests](delivery.md#stacked-pull-requests)). Needs `AXL_GITHUB_TOKEN` too. Unset or blank: no UI merges, no review requests (agents are asked to post them) and the engine gives a manual retarget command, unless a GitHub App or a stored merge token writes instead. Per repository it is the last choice after those two ([GitHub credentials](delivery.md#github-credentials)). Never logged or returned; the Tokens page shows its last 4 characters only. A new token needs a restart. |
| `AXL_GITHUB_APP_ID` | unset | The ID of a GitHub App Axle reads and writes as ([GitHub credentials](delivery.md#github-credentials)). Set together with `AXL_GITHUB_APP_PRIVATE_KEY`; one without the other, or an ID that is not a positive integer, stops startup. Overrides a stored App. |
| `AXL_GITHUB_APP_PRIVATE_KEY` | unset | The App's private key in PEM (PKCS#1 `RSA PRIVATE KEY` or PKCS#8 `PRIVATE KEY`; literal `\n` sequences count as newlines). A key that does not parse stops startup without echoing it. Axle signs short-lived tokens with it and never logs, returns or shows it. |
| `AXL_GITHUB_APP_CLIENT_ID` | unset | The GitHub App's OAuth client ID (shown on the App's settings page; the manifest flow returns it). Set together with `AXL_GITHUB_APP_CLIENT_SECRET`; one without the other stops startup. Overrides a stored App's. A hosted server's [install callback](delivery.md#webhooks) needs it to confirm who installed the App; `axl serve` does not. |
| `AXL_GITHUB_APP_CLIENT_SECRET` | unset | The GitHub App's OAuth client secret, paired with `AXL_GITHUB_APP_CLIENT_ID`. Never logged, returned or shown. |
| `AXL_GITHUB_WEBHOOK_SECRET` | unset | The GitHub App's webhook secret: `POST /v1/forge/github/webhook` checks each delivery's `X-Hub-Signature-256` against it ([webhooks](delivery.md#webhooks)). Overrides a stored App's secret. Unset with no stored App secret: App deliveries answer `404`. Never logged, returned or shown. |
| `AXL_GITHUB_POLL_SECS` | `90` | Seconds between the delivery engine's reconciles while [webhooks](delivery.md#webhooks) are not healthy (or not set up). At least `30`. |
| `AXL_GITHUB_WEBHOOK_URL` | unset | Where GitHub delivers webhooks, an absolute `http(s)` URL such as `https://hooks.example.com/v1/forge/github/webhook`, for when that public address differs from `AXL_PUBLIC_URL` (a private UI behind a public hooks host, [webhooks](delivery.md#webhooks)). Engine Health, `axl status` and `axl github app sync` use it as the expected webhook URL. Unset: `AXL_PUBLIC_URL` plus `/v1/forge/github/webhook`. |
| `AXL_GITHUB_API_URL` | `https://api.github.com` | The GitHub API base. Must be `https://`, except for a loopback host (a test stub). The token is sent only here. |
| `AXL_ENGINE_RECONCILE_SECS` | `600` | Seconds between the engine's full reconciles while [webhooks](delivery.md#webhooks) are healthy (a verified delivery in the last 24 hours, and no bad signature or unreadable request since). While they are not, the engine reconciles every `AXL_GITHUB_POLL_SECS` if that is shorter. At least `60`. |
| *(removed)* `AXL_ENGINE_SHADOW`, `AXL_ENGINE_RULES_FORCE_POLLER`, `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` | | No longer read since the old GitHub poller was removed: the [delivery engine](delivery.md#the-delivery-engine) runs whenever a GitHub credential is configured, within `delivery.github_budget_percent` (default 60 %) of each credential's remaining rate budget ([GitHub budget share](#github-budget-share)). Set, startup names them in a warning. |
| `AXL_ENGINE_LOG_RETENTION_DAYS` | `30` | Days of engine snapshots, decisions (`engine_actions`), shadow comparisons (`engine_shadow_diffs`) and observe log (`engine_observations`, what the Engine page's Health tab reads), and of webhook delivery ids and health counts, kept, swept hourly. `0` keeps them forever. |
| `AXL_SECRET_KEY` | unset | 32 random bytes in standard base64 (`openssl rand -base64 32`). Seals each project's [delivery webhook](delivery.md#signed-webhook) secret and each stored [GitHub credential](delivery.md#github-credentials) (tokens and the App's secrets) at rest (XChaCha20-Poly1305). Unset or blank: webhooks are off (their URLs answer `404`) and the Delivery panel says so; `axl report` with an agent token still works; storing a GitHub credential is refused, and a stored one reports `no_secret_key`. Anything else stops startup naming the variable. Keep it across restarts and upgrades: secrets sealed under another key no longer open, their webhooks answer `404` until you create a new secret, and each stored GitHub credential reports `key_mismatch` (naming the key it was stored under) until you store it again; Axle never falls back to another credential meanwhile. It also keys the web UI's session check, so changing it signs everyone out, and every replica on one database needs the same value ([security](security.md#rate-limits)). Registry remote extensions ([event sinks](extensions.md#event-sinks) included) are signed with secrets sealed under it, so none is called without it. In Helm: `secretKeySecret`. |
| `AXL_METRICS_BIND` | unset | Address of a second listener that serves only Prometheus metrics at `GET /metrics`, in the same forms as `AXL_BIND`, such as `0.0.0.0:9420`. It has **no sign-in**: keep it off the public ingress (see [Metrics](#metrics)). Unset or blank: no metrics listener. It must differ from `AXL_BIND`. |
| `AXL_SUPERVISE` | `on` | Advanced. With role `all`, `on` runs the web and the worker as two child processes under a supervisor; `off` runs every role in one process, as before 0.3 (for tests and debugging). An in-memory SQLite database always runs in one process. See [Process roles](architecture.md#process-roles). |
| `AXL_WORKER_BIND` | a free loopback port | Role `all` with the supervisor: where the worker child serves `/healthz`, `/readyz` and (see `AXL_WORKER_METRICS_BIND`) `/metrics`, in the same forms as `AXL_BIND`. Unset (or port 0): loopback, a port the kernel picks; the worker reports it to the supervisor, which tells the web child, and the start-up log names it (`[worker] axl: starting on http://…`). A fixed port must be free, like `AXL_BIND`'s. It has no sign-in: a non-loopback address exposes the worker's probes and its `/metrics` to anyone who reaches it, so keep it on loopback or a private network. |
| `AXL_WORKER_METRICS_BIND` | unset | Role `all` with the supervisor: the worker child's own metrics listener. Unset: the worker child opens none, and the web child's `/metrics` (on `AXL_METRICS_BIND`) includes the worker's series, every sample labelled `role="web"` or `role="worker"`. |
| `AXL_UI_GALLERY` | `false` | Serves the web UI's component galleries (signed in, like every UI page): the classic one at `/ui/components` and the React one at `/ui/dev/gallery` (its bundle must be built with `VITE_GALLERY=1`), every component in every state, for reviewing a UI change. A development aid; leave it off in production. |
| `AXL_UI_REACT` | `on` | Serves the React UI for the pages it has taken over (today `/ui/usage`; see [web UI](web-ui.md#react-ui)). `off` (or `false`, `0`) is the kill switch: every such URL serves its classic page again, with no restart of anything else. For one request, add `?classic=1` to the URL instead. |

Harness usage-limit stops are stored as normalized window kinds and reset instants; raw
harness output is not stored. Cooldowns are independent per session/account and window, with
a five-hour fallback when the stop has no reset. A known reset can queue a same-session
continuation with the same model selection, including subagents. Chains stop after five
continues, and stops older than 24 hours are not resumed. The owner can cancel a scheduled
continuation from its wait card.

GitHub tokens can be set three ways: in the server's environment (`AXL_GITHUB_TOKEN`,
`AXL_GITHUB_MERGE_TOKEN`), with `axl github token` from the command line, or in the web UI
under [Tokens › GitHub](web-ui.md#github-tokens) (`/ui/tokens#github-credentials`; it was
under Settings before), which lists every credential the server uses (last 4 characters
only), checks and stores a read or write token, and removes a stored one. Its **Create a
read token on GitHub** and **Create a write token on GitHub** links open GitHub's
fine-grained token form on this server's GitHub (from `AXL_GITHUB_API_URL`), pre-filled
with a name, a 90-day expiry and the permissions: read asks for Pull requests, Contents,
Commit statuses and Deployments (read); write asks for Contents and Pull requests (write).
A classic token with the `repo` scope works too, for an organization that does not allow
fine-grained tokens. The CLI and the UI store the same sealed token (both need
`AXL_SECRET_KEY`); environment tokens are changed only in the environment.

Invalid values stop the server at start with a message naming the variable, for example
`AXL_RATE_LIMIT_BURST must be a positive whole number, got "0"`.

### Settings in the database

Preferences that the owner changes while the server runs live in the database, not in the
environment: the board's column cap and delivery layout (one Shipping column or a column
per stage), the default view, the theme, review and wake-up rules
and more. Change them on the web UI's [Settings page](web-ui.md#settings); they take effect on
the next request, with no restart, and agents read them with
[`settings_get`](mcp-tools.md#settings_get). The owner-only `harness.codex.opening_prompt`
setting controls the prompt used by `axl codex` and fresh Codex SessionStart hooks; reset it
on the Settings page to restore the built-in text. The Done column's auto-ack is the
`done.auto_ack_days` setting; the deprecated `AXL_DONE_AUTO_ACK_DAYS` only changes its built-in
default.

`work.max_parallel_builds` (default 3) is enforced: the wake router and autonomy's pick up
and chain give a session new work only while it holds fewer live `claimed` leases (and, for autonomy,
fewer open subagents) than this; a plan being drafted (`planning`) does not count. It also caps autonomy's busy sessions per machine.

`work.max_parallel_plans` (default 2) is enforced too: the wake router gives a task that needs a
plan (`requires_plan` without an approved plan, or the human's Plan this) to a session only
while it drafts fewer plans (live `planning` leases; a submitted plan waiting on you does not
count) than this, and to the one drafting the fewest. The build cap does not apply to those, nor
autonomy's open-subagent cap, so a busy coordinator still writes plans; autonomy's pick up and
chain offer them the same way. Approving a plan turns it into a build the session
already holds, which can take it one past `work.max_parallel_builds`.

**Settings are cached for up to 30 seconds.** The server keeps the settings it read for 30
seconds (and each machine's harness limit readings for 60). A change made through the server
(the Settings page, an autonomy kill switch) clears its cache at once, so it applies on the
next request. A change the server does not make itself, such as an edit of the `settings`
table in the database or a write by another server process on the same database, takes
effect within 30 seconds, with no restart.

**Projects and agents are cached for up to 30 seconds too.** Every agent call names its
project and agent, and every page labels cards with them, so the server keeps those rows for
30 seconds instead of reading them on each request. A change made through the server
(renaming or moving a project, renaming or releasing a machine, replacing or revoking a
token, importing an archive) clears that cache at once. A change made directly in the
database, or by another server process, shows within 30 seconds. Sessions, tokens and
machine aliases are never cached: a revoked token is refused on its very next request. The
server-wide switches (the wake pause) follow the settings cache above.

**Quiet hours use the server's local time.** The `work.quiet_hours` ranges are read in the
time zone of the machine `axl serve` runs on, daylight saving included: set `TZ` (for example
`TZ=Europe/Berlin`) in the server's environment to choose it. With `TZ` unset a container
usually runs in UTC. The official image includes the zone database. A range includes its
start and excludes its end, and one whose end is earlier than its start runs past midnight
(`22:00`-`07:00`). A wake that was deferred because its session was busy (see
[wake-ups](concepts.md#wake-ups)) is held by quiet hours too and stays pending until they end.
The shared wake decision records why an intent is sent, held, or dropped. Held work is
reconsidered on each wake tick, including after a temporary session cap clears. Autonomy
mode `off`, the server-wide wake pause, and quiet hours continue to block their applicable
wake intents.

<a id="recurring-tasks"></a>**Recurring tasks use the server's local time too.** `work.schedules`
(per project) maps a schedule name (lowercase letters, digits, `-` and `_`) to
`{"title", "body", "when", "if_open", "start_now", "priority", "job"}`; only `title` and
`when` are required:

```json
{"standup": {"title": "Write the standup notes", "when": "weekly mon 09:00",
             "if_open": "skip", "start_now": false, "priority": "normal"}}
```

`when` is a preset (`daily 09:00`, `weekly mon 09:00`, `monthly 1 09:00`, days 1 to 28) or a
5-field cron expression (`minute hour day-of-month month day-of-week`, with `*`, lists,
ranges and `/n` steps, months and weekdays also by name). The server checks every minute and
creates each due slot's task once (see [recurring tasks](concepts.md#recurring-tasks)).
`if_open`: `skip` (the default) waits until the schedule's last task is closed (done or
cancelled), then creates one task for the latest due slot; `stack` creates each slot's task
even while the last one is open. `start_now` (default `false`) routes the task at once;
otherwise it is announced like any new open task. `priority` is `low`, `normal` (the
default), `high` or `urgent`. Slots missed while the server was down make one task. A new
schedule fires only from its next slot (one up to 10 minutes past still counts). Across a
daylight-saving change a run can be an hour off.

`job` (optional) names a [standing job](task-sources.md#standing-jobs) of the project, so the
schedule belongs to it: while the job is enabled, each task the schedule creates gets the
job's host or harness pin as its eligibility, records the job, and carries the job's
instructions after the body, as a task source's imports do. A disabled or deleted job creates
the task with no job. Saving refuses a name the project has no job of, and any `job` in your
defaults (a job belongs to one project). The form shows it as **Standing job**, a choice of the
project's jobs, **None** by default.

<a id="event-triggers"></a>**Event triggers turn events into plan-first tasks.** `work.triggers`
(per project, also from [config files](#settings-from-config-files)) maps a rule name (lowercase letters,
digits, `-` and `_`) to `{"on", "title", "body", "key", "where", "contains", "pick",
"priority", "job", "min_severity"}`, at most 20 rules:

```json
{"bugs": {"on": "webhook", "title": "Bug report", "body": "Triage the reported bug.",
          "key": "/issue/id", "where": {"/action": "opened"},
          "contains": {"/issue/labels": "bug"}, "pick": ["/issue/title", "/issue/url"],
          "priority": "high"}}
```

`on: webhook` rules match events POSTed to the project's signed
[task hook](delivery.md#task-hook); `ci_failed` rules watch the project repository's
default branch ([red default branch](delivery.md#red-default-branch)); `security_alert` rules
watch Dependabot and code scanning alerts. Their optional `min_severity` is `low`, `medium`,
`high` or `critical` (default `low`). `title` is required for a webhook rule; `body` is
optional. `key`, `where`,
`contains` and `pick` take JSON pointers ([RFC 6901](https://www.rfc-editor.org/rfc/rfc6901),
`/issue/id`), and only webhook rules have them: `where` maps a pointer to the JSON value the
event must hold there (`7` is not `"7"`), `contains` to a substring the value there must
contain (a non-string value is read as its JSON), and `key` must point at a value. Rules are
tried in name order; the first whose `where`, `contains` and `key` all match wins. There is
no template language: the task's title is your `title`, `: `, and the key's value (one line,
at most 60 characters); its body is your `body`, then the `pick`ed values, each escaped and
framed as untrusted data. Every trigger task needs a plan you approve. `priority` is `low`,
`normal` (the default) or `high`, never `urgent`. `job` names a standing job of the project,
as for [recurring tasks](#recurring-tasks).

Events with the same key are one thing: while the key's latest task is open, a later event is
a post on that task (framed the same way), not a new task; once it is done or cancelled, the
next event opens a new one. Without a `key`, the event's delivery id is the key, so each
event is a task of its own. A project's triggers create at most 10 tasks an hour.

A `ci_failed` rule takes only `title`, `body`, `priority` and `job`. A `security_alert` rule
also accepts `min_severity`:

```json
{"main-red": {"on": "ci_failed", "title": "main is red", "body": "Fix the build first."}}
```

When a check run or the commit status fails on the current head of the project repository's
default branch, it opens one plan-first task (source `github-event`; without a `title`,
`<branch> is red in <repo>`), whose body names the commit and, framed as untrusted data, the
failing checks. While that task is open, further failures add nothing. Once every check on
the head passes, an unclaimed task is cancelled with a note naming the green commit, and a
claimed one gets that note once. The next red opens a new task that names the previous one.

**Plans are written on the best model.** `work.planning_model` maps a harness to the model
its agents write a [plan-gated](concepts.md#the-plan-gate) task's plan on, in a subagent,
whatever model the agent itself runs: `{"claude-code": "fable", "codex": "best"}`.
A harness not listed, or `best`, uses the best model the agent's machine reports. Each
bridge asks its harness once which models it can run and sends the list to
[`POST /v1/models`](http-api.md#post-v1models); the newest list per host and harness counts.
For Claude Code, best is the reported alias of the highest line in the fixed order `mythos`,
`fable`, `opus`, `sonnet`, `haiku` (neither harness says which model is the most capable,
and Claude Code's `default` is the everyday model, not the top one), and `fable` when
nothing was reported. An alias is what the Agent tool's `model` takes, and Claude Code maps
it to the newest model of that line. For Codex, best is the model its app-server marks
default (`model/list`); with no list, and for the other harnesses, Axle names none and the
agent uses its most capable model. The default `{}` is best everywhere. Harness names are the ones `axl install` knows
(`claude-code`, `codex`, `opencode`, …); a model is one word of at most 100 characters. The
Settings page edits it as `harness = model` lines and lists, under the editor, the models
each machine reported, with the default marked. `task_claim` names the model in its
`next_step`. When Axle wakes a Codex session about a task in `planning`, the turn starts on
that model (`turn/start`'s `model`), and the next other wake switches the thread back to
its own model. The plan's card shows the model the agent reported (or "Model not
reported"); a plan without one is still accepted. It covers the plan of a
[reprioritize task](concepts.md#reprioritize-plans) too: the new order is written on the
same model.

**Duplicate warnings.** `tasks.duplicate_min_score` (a number from 0 to 1, default 0.5, per
project) is the lowest score at which [`task_create`](mcp-tools.md#task_create) and
`task_request` list a task as one of the new task's `possible_duplicates`. Raise it to warn
less often; a path match alone scores 0.5. A value outside 0 to 1, or not a number, is
refused.

**Autonomy** (`work.autonomy` and the `work.autonomy_*` keys, listed on the
[Settings page](web-ui.md#settings)) is off by default; see [autonomy](concepts.md#autonomy).
The daily API budgets count from midnight in the server's local time, like quiet hours.
`work.autonomy_limit_percent` (50 to 100, default 80) is the share of a subscription
account's 5-hour or weekly window at which autonomy will stop waking its sessions until that
window resets; a reading older than 15 minutes, or past its reset, counts as no reading (see
[harness limits](concepts.md#harness-limits-and-autonomys-gate)). Once the harness reports
the new window under the limit, autonomy resumes by itself. The same limit applies outside
autonomy: the router skips a session at it when it places queued, requested, given-back and
child tasks, and new-task wakes skip it too (see [waking](concepts.md#harness-limits-and-autonomys-gate)).
New-task wakes go to the session with the most headroom first, and to the others only if it
has not claimed the task within 2 minutes (see [new tasks](concepts.md#new-tasks)).
`work.claim_over_limit` (per project, `warn` or `refuse`, default `warn`) decides what
[`task_claim`](mcp-tools.md#task_claim) with `next: true` does for a caller whose account is
at the limit: `warn` claims and adds a `capacity` warning to the result, `refuse` claims
nothing and says why. Claiming a task by id only ever warns.
The same threshold also drives a one-line usage warning in supported SessionStart and
UserPromptSubmit hooks, and in bridge tool notices for harnesses without those hooks. It shows
the 5-hour and weekly windows at or above the threshold, with reset times in the server's
local time. Each window warns once per threshold crossing; a newer usable reading below the
threshold rearms it.
`work.autonomy_max_nudges` (1 to 10, default 3) is how many nudges without progress flag a
task to you: after that many it shows in Needs you as **No progress**, and autonomy keeps
nudging it (every 60 minutes past the backoff of 5, 15 and 30 minutes). Autonomy never
blocks or drops a task it holds; to stop it, reply in the task's thread, release it, or turn
`work.autonomy` off. `work.stall_minutes` also bounds a lost turn end: a live session busy
twice that long with no tool call counts as idle again for wake-ups.
`work.autonomy_reminder_minutes` (1 to 240, default 15) limits how often a session receives
an end-of-turn reminder when it made no recorded progress on its claimed tasks. Progress
means a task post, push or status change during that turn. `work.autonomy_busy_minutes`
(1 to 240, default 15) controls the informational Needs you hint shown for a session that
remains busy without tool activity. The hint clears when activity resumes or the session
goes idle; it does not escalate to you. Both settings apply only when autonomy is enabled.

<a id="automatic-plan-approval"></a>**Automatic plan approval.** `work.plan_auto_approve`
(per project; `off`, `immediate`, `5m`, `15m` or `1h`; default `off`) lets a small,
low-risk plan go ahead without your **Approve**. Axle checks every submitted plan
([`task_propose_plan`](mcp-tools.md#task_propose_plan); no opt-in is needed, and an optional
`auto_reason` is shown to you) and approves one that passes every gate it checks itself: a
task you created, or one an agent in the task's own project created (a peer request from
another project, a task another project's agent filed and an import still need you), sized
XS or S, with no options and no open question to
you, at least one declared path and every declared path low risk, and no
migration, contract, rebuild or new-setting step. With `5m`, `15m` or `1h` the plan waits
that long with a countdown and a **Stop** button on the board, the task page and Needs you;
`immediate` approves it right after it is saved, so there is no veto window. Since agents
size their own tasks and declare their own paths, keep `work.plan_low` narrow (docs, tests)
and use a window of `15m` or more. Plans submitted before you turn it on stay manual. Every submission sends
you one plan notification, naming the deadline when one is set. At the deadline Axle reads
every gate and this setting again in one transaction: a failed gate, a changed setting, your
Stop, a new plan, a manual decision or a cancellation leaves the plan for manual review, and
nothing rearms it except a new submission. The decision is a job in the shared effects queue
(`plan_auto`), checked at startup and every 15 seconds, so a restart keeps the deadline and
another server picks up a job whose worker died. The approval records an ordinary
`plan_approved` event (for a plan-only task, `backlogged`) with `auto` evidence, tells the
planner and queues the builder's wake as a pending wake, which the wake service retries under
the usual pauses and limits. `work.plan_low` (per project, a list of globs, empty by default,
at most 200) adds paths that count as low risk for this only; it never changes how a pull
request is tiered. A path matching no glob counts when the tiers' default is `low` (the `high` list is then the only fence), and a `high`
match always wins: a file name must match the glob, while a directory or wildcard path loses
to a glob with a fixed prefix it may overlap (`src/http/**` beats `src/**`) or whose name one
of its own segments matches (`**/auth*/**` beats `src/auth/**`; a wildcard segment such as
`*.md` is compared as a pattern, so `**/*secret*` beats `docs/*.md`). A name-only glob such as
`**/*secret*` does not refuse `tests/node_exec/**`: auto-merge still checks each changed file
of the pull request. Paths under `migrations/` or `src/settings.rs` never qualify. Both keys
are gated in config files.

<a id="stale-holders"></a>**Stale holders.** `work.stall_release_hours` (per project, 0 to
720, default 24; 0 turns it off) releases a task whose holder has gone quiet: no session of
the holding agent made a tool call for that many hours. A worker checks every 10 minutes and
releases

- a `blocked` task, unless it waits on you or on another task (those are never released);
- a `review` or `delivering` task, only while its PR conflicts with its base or fails CI (a
  clean PR may be waiting on a reviewer, not its owner).

The task goes back to `open` for any agent, an approved plan is kept, and Axle records a
`force_released` event (payload `{"by": "stall", "quiet_hours"}`) with a note in the thread,
then routes the task as new work. Work that is only on the holder's host (a workspace is
recorded, no clean push is, and no PR is open) is never released: Axle sends you one
high-importance note naming the host and path instead (a `stall_escalated` event), once until
something else happens on the task. Every write is guarded on the task's version, so several workers do each
change once. On upgrade, tasks that are already stale reopen within about 10 minutes.

<a id="fruitless-releases"></a>**Fruitless releases.** `work.fruitless_release_limit` (per
project, 0 to 50, default 3; 0 turns it off) parks a task agents keep picking up and putting
down. Before the wake queue routes a task, Axle counts its claim rounds that ended with no
work, newest first: a `released` by an agent, a `force_released` or `released` by Axle (a
stale holder or a fleet run, payload `by`), a `lease_expired_takeover`, and a task that
arrives claimed or planning with its lease run out. The count stops at the first sign of
work or of you: a PR linked or relinked, its files or declared paths, a plan submitted or
approved, an `axl check`, a delivery stage, a block, a workspace set explicitly (not the
automatic one), an edit, a link, a priority or requirements change, an unblock, a Start, an
approved request, or a move to the backlog. A message you post in the task's thread after
the oldest counted release starts the count again too. Your own **Force release** is
neither. At the limit Axle moves the task to the [backlog](concepts.md#the-backlog) instead
of routing it, unowned and unsanctioned (a `backlogged` event with payload
`{"reason": "fruitless", "cycles", "last_note"}`), posts one system note in its thread for
its creator, and shows it in Needs you as **Keeps being released**. **Start** routes it again
with a fresh count. A task with a started subtask is never parked.

**Review requests** (per project, all enforced): how Axle asks for each
[review round](delivery.md#review-rounds-and-findings) after the first, and whose review answers.

| Key | Values | Default | What it does |
|---|---|---|---|
| `review.request_message` | text, 1 to 500 characters | `@codex review` | The comment Axle posts to ask for a round: any bot's words work (`@coderabbitai review`, `/gemini review`, …). Axle always adds a line under it, `_Requested by Axle on behalf of <owner>, round N of M, head <short sha>_` (for a [re-check](delivery.md#review-rounds-and-findings), which does not count toward `review.max_rounds`, `re-check (not counted; N of M rounds used)` in place of `round N of M`), then, from round 2 on, a line asking for an incremental round (`_Review only the changes since your last reviewed head. Skip nits and pre-existing issues, and do not reopen resolved threads._`), and the hidden marker `<!-- axl:review-request -->`. `<owner>` is the login of your stored GitHub token, else of `AXL_GITHUB_MERGE_TOKEN` (asked of GitHub once per process; "the merge token's account" when GitHub does not answer), else the repository's owner. In Axle itself there is one owner per workspace, so tokens are per workspace; an embedder can attach tokens per user through `GithubCredentials` (`ReviewContext` names the task). |
| `review.request_as` | `app`, `pat`, `none` | `app` | Who posts it. `app`: the write credential (the GitHub App where it is installed, else a token). `pat`: your own token (the stored merge token, else `AXL_GITHUB_MERGE_TOKEN`), never the App. `none`: turn off outbound review requests and prompts to post them. Some review bots, Codex among them, ignore requests posted by an app or bot account; posting with your own token makes them answer. With `pat` and no usable token Axle posts with the App, says so in the comment ("Posted with the GitHub App: review.request_as is pat, but …") and in the server log. Axle does not detect bots itself. |
| `review.reply_as` | `app`, `pat`, `agent` | `app` | Who posts review-thread replies made through `pr_thread_reply`. `app` uses the GitHub App/write credential; `pat` uses your stored token or `AXL_GITHUB_MERGE_TOKEN`; `agent` tells the caller to use its own GitHub login. If the App cannot write pull requests, Axle returns an explicit agent fallback. Independent of `review.request_as`. |
| `review.first_round_wait` | 1 to 240 minutes | `15` | How long the reviewer has for its own first round on a PR that is not a draft and whose CI is not failing, counted from when the PR was opened or marked ready for review. With no round by then, Axle requests round 1. When the reviewer replies without reviewing (a setup message, a usage limit, an error), Axle requests round 1 at once. Round 1 counts toward `review.max_rounds`. |
| `review.reviewer_login` | a GitHub login, with or without `[bot]` | `chatgpt-codex-connector[bot]` | The account whose reviews, receipts and badged comments are review rounds and findings, and answer a request. Reviews from other accounts (Codex's, once you set another) do not. |

Axle recognises a request by its marker, by a line starting with `review.request_message`'s
first line, or by a line starting with the old `@codex review`, so requests already on a PR
keep their round counts after you change the message.

With `review.request_as = none`, the dependent request settings, `review.max_rounds` and `review.first_round_wait` are
disabled in Settings while their saved values are retained. Axle still reads external reviews
and uses the existing clean-review and resolved-thread checks for auto-complete; turning off
requests does not turn off those merge-safety checks. Local review and the blocking severity
setting remain active.

**Local review before pushing** (per project, all enforced): agents review their own diff
locally before each push of a pull request branch and fix what it finds, so the review rounds Axle
requests on GitHub become a final check. Local rounds do not count toward `review.max_rounds`.

| Key | Values | Default | What it does |
|---|---|---|---|
| `review.local` | on / off | on | "Review locally before pushing". Off: agents skip it. |
| `review.local_rounds` | 1 to 5 | 2 | Most rounds (a review run plus its fixes) before a push; agents stop early once a round finds nothing at `review.blocking_severity` or worse. |
| `review.local_reviewer` | `auto`, `codex`, `claude` | `auto` | Who reviews. `auto` uses the other vendor (Codex for a Claude agent, Claude for a Codex agent) when it is available, else the agent's own; for other harnesses, whichever has headroom, Codex first. |
| `review.source` | `github`, `local`, `either` | `github` | Where a pull request's review may come from. `github`: only `review.reviewer_login`'s rounds. `local`: Axle requests no GitHub review rounds; it queues a [review job](http-api.md#local-reviewer-v1review-jobs) for each head at once, and a reviewer worker on another machine runs it ([`axl reviewer`](cli.md#axl-reviewer)); a clean receipt on the head counts as the review for auto-complete and auto-merge. `either`: the reviewer account first, then a review job once `review.first_round_wait` passed since Axle first saw the head waiting (or since the PR became ready, if later). A job is queued only for an open, non-draft PR whose CI is not failing and whose review threads are settled, once per head; it asks for `review.local_reviewer`'s reviewer (`auto`: Codex). Receipts do not carry across a rebase. |
| `guardrails.enforce` | `off`, `warn`, `block` | `off` | What `task_complete` does when the task has a recorded push and no passing or overridden [`axl check`](guardrails.md) result for the pushed head. `off`: completes it. `warn`: completes it and adds a thread note. `block`: refuses it until a check of that head passes or every blocking rule is overridden with a reason. A task with no recorded push is never held, and the delivery engine's auto-complete is not gated. |

Agents learn whether to review, and with whom, from `review_local` in
[`whoami`](mcp-tools.md#whoami). It is gated on subscription headroom at
`work.autonomy_limit_percent`, read from the limit readings of the reviewer's account on the
agent's machine. The other vendor counts as available only when that machine has a usable
reading for it under the limit; the agent's own vendor, or a reviewer named outright, fails
open: no usable reading allows it, and only a reading at the limit holds it.

**Review requests on GitHub** (per project): `review.request_as` chooses how Axle asks for
the next Codex review after a findings round. Set it to `pat` to use a write token,
`app` to use the GitHub App where installed (otherwise a token), or `none` to turn off
outbound review requests and agent prompts that would ask someone to post them. `none`
does not change local review, review severity, observation of reviews already made, or the
clean-review and resolved-thread checks before auto-complete.

**Auto-merge** (off by default). Axle merges a pull request by itself only when every gate
passes: its task is delivering with no open subtasks, the configured reviewer's clean round
is on its head, CI is green on the head, main is not red, the change is low risk and it is
not a release pull request. Turn on `shadow` first: the `auto_merge` engine rule then records
what it would merge on the Engine page, and nothing is sent. Switch to `on` once those
decisions look right. See [Auto-merge](delivery.md#auto-merge).

| Key | Scope | Values | Default | What it does |
|---|---|---|---|---|
| `delivery.auto_merge` | per project | `off`, `shadow`, `on` | `off` | `shadow` records what auto-merge would merge without merging; `on` merges (or enqueues, where the base branch has a merge queue) with the merge credential, never as an admin. |
| `delivery.merge_queue_attempts` | per project | 1–20 | 3 | Total attempts to admit a PR or stack before auto-merge waits 30 minutes. The count includes the first enqueue. Explicit permission, rule and configuration refusals appear in Needs you immediately. |
| `delivery.auto_merge_tiers` | per project | JSON `{"presets": [names], "high": [globs], "low": [globs], "default": "high" \| "low"}` (`presets` optional) | see below | Which changed paths make a pull request high or low risk; only low-risk ones are merged. |
| `delivery.auto_merge_presets` | your defaults only | JSON `{"<name>": {"description": text, "high": [globs], "low": [globs], "default": "high" \| "low"}}` | `{}` | Your own presets, which risk tiers name as `custom:<name>`. At most 50. |
| `delivery.pr_labels` | per project | JSON `{"mode": "shadow" \| "live", "names": {key: name}}` | `{"mode":"shadow","names":{}}` | Plan or reconcile Axle-owned labels on linked pull requests. Live mode requires GitHub App Issues: write. A key is one of `axle`, `feature`, `bug`, `performance`, `refactor`, `docs`, `tests`, `chore`, `ci`, `build`, `security`, `breaking`, `release`, `revert`, `dependencies`, `risk:high`, `risk:low`, `stacked`, `auto-merged` (a PR auto-merge merged or queued; removed if it leaves the queue unmerged), `dequeued` (a PR that left the merge queue unmerged; kept), `agent` (the prefix of `agent:<harness>`); a key not named keeps its default name, the key itself. The web UI edits it as a mode and `key = Name` lines. |
| `delivery.pr_checklist` | per project | on / off | on | Keep a [verification checklist](delivery.md#verification-checklist) in each linked PR's body (specs, guardrails, local review, CI, review threads at the head). Cosmetic: no gate reads it. Set it to `false` (in the Settings page or the repo config file) to opt out; Axle then leaves PR bodies alone. |
| `delivery.pr_checklist_items` | your default, per project | JSON list `[{"id": text, "text": text, "reset_on_push": bool, "check": "extension:<name>"}]` | `[]` | Your own items for the [verification checklist](delivery.md#extra-items), after Axle's. An `id` is lowercase letters, digits and `-`, unique; `text` is one line of at most 120 characters; at most 20 items; `reset_on_push` defaults to false. `"check": "extension:<name>"` makes an item one only that extension ticks (`axle.pr_checklist_item`, per head; not with `reset_on_push`). Allowed in the repo config file. |
| `delivery.auto_merge_release_prs` | per project | on / off | off | Let auto-merge merge release pull requests too. |
| `delivery.triage_unlinked_prs` | per project | on / off | off | Open a "Triage PR #N" task for each open pull request in the project's repo that no task holds, so an agent links it to its task or creates one. Drafts, bot authors and release branches are skipped; at most 3 are open per project. See [Unlinked-PR triage](delivery.md#unlinked-pr-triage). |
| `delivery.approval_max_growth` | per project | 0–1000 | 25 | How much a high-risk pull request you approved may grow, in percent of its changed lines at approval, before auto-merge asks you again. Growth of 20 lines or less never asks again; a changed path outside the approved files and the task's declared paths always does. |
| `delivery.auto_merge_paused` | your defaults only | on / off | off | Stops auto-merge in every project at once, whatever each project sets. |
| `delivery.auto_restack` | per project | `off`, `shadow`, `on` | `shadow` | When a stacked parent PR is force-pushed: `on` rebases a child onto the new head with the write credential when its own commits touch none of the paths the rewrite changed, leased on the child head Axle last saw, and otherwise sends the restack note; `shadow` records what it would do on the Engine page; `off` only sends the note. See [Auto-restack](delivery.md#auto-restack). |
| `delivery.auto_merge_guard` | per project | `off`, `warn`, `pause` | `warn` | The follow-up guard: when the project's follow-up rate over the last 30 days goes above `delivery.auto_merge_guard_rate` on at least `delivery.auto_merge_guard_min_merges` merges, `warn` leaves you a note in Needs you and `pause` also turns `delivery.auto_merge_paused` on. Only projects whose auto-merge is not off are watched. See [the guard](delivery.md#the-follow-up-guard). |
| `delivery.auto_merge_guard_rate` | per project | 1–1000 | 200 | Follow-ups per 1,000 merges above which the guard acts. |
| `delivery.auto_merge_guard_min_merges` | per project | 5–1000 | 20 | The fewest merges in the guard's window before it judges the rate at all. |

**Release and deploy** (per project, with All projects defaults). These five keys hold what
the Project page's Delivery form sets; a new project starts from the All projects values.
None is gated, and a config file may set them.

| Key | Scope | Values | Default | What it does |
|---|---|---|---|---|
| `delivery.stages` | per project | a list of `in_pr`, `merged`, `released`, `deployed` (stored in that order) | `[]` | The stages a task passes after its agent completes it; it is done at the last one. None: done when the agent completes it. |
| `delivery.release_source` | per project | `auto`, `github_releases`, `github_tags`, `generic`, `none` | `auto` | Where Axle learns a merged change was released. `auto` is `github_releases` for a `github.com` project and `generic` (`axl report` and the signed webhook only) otherwise; a GitHub source on a project that is not on `github.com` counts as `generic`. |
| `delivery.tag_pattern` | per project | a tag prefix such as `v*`: at most 64 characters of `A-Z a-z 0-9 . _ / -`, with an optional `*` at the end | `""` | Only tags and releases matching it count. Blank counts every tag. |
| `delivery.deploy_source` | per project | `auto`, `github_deployments`, `generic`, `none` | `auto` | Where Axle learns a release was deployed; `auto` as for `delivery.release_source`. |
| `delivery.required_environment` | per project | an environment name: at most 64 characters of `A-Z a-z 0-9 . _ -` | `production` | The environment a deployment must reach for a task to count as deployed. |

Upgrading copies each project's saved Delivery form values into that project's own
settings, only where they differ from these defaults. For one release the per-project
`project_delivery` row is kept in step both ways: a Project page save writes the keys it
changes as the project's settings, and a settings change (All projects, a project, or a
config file) is written to each project's row within 15 seconds, so a rolled-back server
still reads the values in force.

`delivery.auto_merge_tiers` rules: a path matching a `high` glob is high even when a `low`
glob matches it too; a path matching neither takes `default`; a renamed file is checked with
both its new and its old path; and a pull request is high risk when any of its paths is, when
its changed-file list is incomplete, or when it lists no files. Globs follow task paths: they
are relative to the repository root, `*` does not cross `/`, `**` matches any depth, and a
glob without wildcards also covers what is beneath it. Each list holds at most 200 globs. The
default:

```json
{"high": ["migrations/**", "src/store/**", "src/delivery/github/credentials.rs", "src/auth*/**",
          ".github/**", "Cargo.toml", "Cargo.lock", "deny.toml", "release-plz.toml",
          "deploy/**", "Dockerfile*"],
 "low": [],
 "default": "high"}
```

**Presets.** Risk tiers can name presets instead of spelling every glob out:
`{"presets": ["laravel", "react", "helm"], "high": [], "low": [], "default": "high"}`. Each
preset is a layer, and the value's own `high`, `low` and `default` are the last one. The
layers merge when the engine reads them: every layer's `high` globs and `low` globs count (a
high glob still beats a low one), and the default is `high` if any layer's default is. A
project's own lines can only add to a preset; to loosen one, make your own copy. A name that
does not exist (a deleted custom preset, a typo) makes **every** path high risk, and the
auto-merge decision says which name. A value names at most 20 presets. An Axle release older than presets
refuses a value that names them and uses your defaults' tiers instead, so pause auto-merge
(`delivery.auto_merge_paused`) before rolling back past it.

The built-in presets ship with Axle (`src/delivery/engine/tier_presets/*.toml`); each is high
by default, so only what it lists as low can be merged:

| Name | For | Low risk |
|---|---|---|
| `rust` | a Rust crate or workspace | Markdown, images under `docs/`, tests, benches, examples |
| `node` | a Node.js or TypeScript package | Markdown, images under `docs/`, test files and directories |
| `react` | a React front end | Markdown, images, tests, stories, translation data (JSON, YAML, PO) |
| `nextjs` | a Next.js app | Markdown, images under `docs/` and `public/`, tests, stories, translation data (JSON, YAML, PO) |
| `laravel` | a Laravel app | Markdown, images under `docs/`, tests, JSON translations |
| `helm` | Kubernetes manifests and Helm charts (every YAML file is high) | Markdown, images under `docs/` |
| `terraform` | Terraform or OpenTofu | Markdown, images under `docs/` |
| `docs` | a documentation site | Markdown, reStructuredText, images (not MDX, which runs code, nor the site's code, hooks or templates) |

Each also lists high-risk globs (manifests, lockfiles, migrations, auth, env files, CI,
deployment), which win over any layer's low globs. A release that changes a built-in preset
changes every project that names it; the changelog says so.

Your own presets live in `delivery.auto_merge_presets` (your defaults only) and are named
`custom:<name>` in risk tiers. A name is lowercase letters, digits, `-` and `_` (up to 40
characters); a description is one line of up to 300 characters; the lists follow the same
glob rules as risk tiers. The web UI edits them as one group of fields per preset (an empty
group adds one, clearing a name removes it), and the risk-tiers row can test a path against
the merged tiers and list what each chosen preset covers; see
[Lists of globs](web-ui.md#lists-of-globs).

Repo-local presets may also be stored as `.axle/presets/<name>.toml` in the synced workspace
repo and named `local.<name>` in `delivery.auto_merge_tiers.presets`. They accept only the
tier-two fields `name`, `description`, `default`, `high`, `low` and optional `detect`. A
malformed file refuses the synced snapshot. New or changed contents open an owner-reviewed
config change; the last approved preset remains live until approval, and these risk changes
are never auto-applied.

An approved [registry preset](extensions.md#project-packs) can add a custom preset to
one project's view without changing the shared catalog. It counts toward the same
50-preset limit.

### Settings from config files

Settings can also come from two files in git, read at a merged commit of the default branch
once the workspace repo is bound. `axl config validate [path]` can check a file before the
server is configured to read it. They are two more layers; from lowest to highest:

| # | Layer | Shown as |
|---|---|---|
| 1 | Built-in default | `default` |
| 2 | The workspace repo's `axle.toml` | `workspace_repo@<commit>` (Settings: "Set by the workspace repo's axle.toml @ abc1234") |
| 3 | Your defaults (Settings page) | `user` |
| 4 | The project repo's `.axle/config.toml` | `repo_file@<commit>` (Settings: "Set by this project's .axle/config.toml @ abc1234") |
| 5 | The project's overrides (Settings page) | `project` |

A higher layer wins, so the Settings page stays on top. File values are never copied into
the `settings` table: each file is kept as a snapshot, and the newest one that passed its
checks is the layer.

```toml
# axle.toml, in the workspace repo
version = 1
lock = ["review.blocking_severity"]

[settings]
review.max_rounds = 3
review.blocking_severity = "P2"
delivery.auto_merge_tiers = { high = ["migrations/**"], low = [], default = "low" }
```

- **Keys.** `review.max_rounds = 3` under `[settings]` and `"review.max_rounds" = 3` read
  the same. An object-valued key is a nested table. Every value passes the same check as on
  the Settings page.
- **Locks.** A key listed in `axle.toml`'s `lock` takes the workspace value, or the built-in
  default when the file sets none; your defaults, the repo file and the project's override
  are ignored for it, and the Settings page shows its row locked, with the commit, and
  its controls disabled. `work.autonomy` cannot be
  locked, so the autonomy kill switch always stops it.
- **A repo file** (`.axle/config.toml`) may set only per-project keys, and may not hold
  `lock`. Either file may declare `[[registry]]` subscriptions, each pinned to a full
  commit `rev` (see [Extensions and registries](extensions.md)). A repo file may also
  declare its own declarative rules as `[[extension]]` entries named `local.*`
  (`kind = "rule"` only, no `net:` permission); they run in shadow until `[extensions] live`
  names them and you approve that change (see
  [Repo-local rules](extensions.md#repo-local-rules)). A `[worktree]` table is checked but
  never a setting (see [Task worktrees](#task-worktrees-worktreeinclude-worktree)).
- **Refused whole.** A file that does not parse, has no `version = 1`, names an unknown key,
  has a bad value, sets a key twice, names a key no file may set, or is over 128 KiB is
  refused as a whole. The last file that passed stays in force. The Settings page lists a
  refused file under **Config files** with every reason and its commit, and says which
  version is still in use, until a file that passes is read.
- **Gated keys wait for you.** A file that changes a gated key, tighter or looser, or adds
  or removes it, opens a pending change, and the value in force stays until you approve
  on the Settings page: the key's row shows the file, its commit, the value in force and
  the file's value, with **Approve change** and **Reject change**. Approving puts the
  file's value in force; rejecting keeps the value in force (the same file does not ask
  again; a newer commit of the file that still differs asks again). A change to `lock` shows under
  **Config files** at the top of the page. A newer file replaces the older file's pending
  changes. Changes to `lock` wait too, unless
  the workspace repo's binding trusts merges (then its gated keys apply at once as well; a
  repo file's never do).

**Gated** (42) include `delivery.auto_merge`, `delivery.merge_queue_attempts`, `delivery.auto_merge_tiers`,
`delivery.auto_merge_presets`, `delivery.auto_merge_release_prs`, `delivery.triage_unlinked_prs`, `delivery.auto_merge_guard`,
`delivery.auto_merge_guard_rate`, `delivery.auto_merge_guard_min_merges`,
`delivery.approval_max_growth`, `delivery.allow_ui_merge`, `delivery.auto_complete`,
`delivery.write_credential`, `delivery.auto_restack`, `delivery.engine_rules`, all eleven
`review.*` keys, `guardrails.enforce`, `work.autonomy`, `work.autonomy_idle_minutes`,
`work.autonomy_max_nudges`, `work.autonomy_limit_percent`, `work.autonomy_daily_budget`,
`work.autonomy_daily_budget_all`, `work.require_plan_default`,
`work.plan_auto_approve`, `work.plan_low`, `work.auto_start_peer_requests`, `fleet.auto_dispatch`, `agent.instructions`,
`sources.trusted_owners`, `registry.official` and `registry.official_repo`.

**Never from a file** (8; a file naming one is refused): `delivery.auto_merge_paused`, the
four `knowledge.embeddings_*` keys, `harness.codex.opening_prompt`, `ui.theme` and
`ui.default_view`.

Every other key applies as soon as the file is read.

#### The workspace config repo

One repository per workspace holds `axle.toml` at its root. Bind it as the owner with
`axl config bind owner/repo [--branch <branch>] [--trust-merges]` (or
`POST /v1/admin/config/bind`); the default branch is used unless `--branch` names another.
The binding keeps the repository's numeric id, its name, the branch and **trust merges**
(off by default: gated keys and `lock` changes from it wait for you like any file's). Binding
again with another repository or branch starts its sync afresh.

- **Sync.** A `push` webhook for the bound branch queues a sync, and a background job (on
  every worker, per workspace) reads the branch's head within 30 seconds; webhooks can
  arrive out of order, so the head is always what applies, never an older pushed commit.
  Every hour, and on the engine's reconcile interval while webhooks are unhealthy (a
  PAT-only setup has none), the head is read the same way. `axl config sync` reads it at
  once. A blob that has not changed is a no-op, so a doubled or missed webhook is harmless.
  One sync runs at a time per workspace, so an older read never lands after a newer one;
  a sync that was reading when the repo was re-bound applies nothing.
- **What is read.** `axle.toml` at that commit and, if present, `axle-registry.toml` beside
  it (checked like a registry index, `docs/extensions.md`; its extensions are not offered
  yet, so for now it is only validated). A file that fails any check,
  either of the two, or a missing `axle.toml`, refuses the commit whole: the last good layer
  stays and the error shows in `axl config status` and on Settings › *Config repo*.
- **Applying.** Ungated values apply at once; gated ones open pending changes. A sync that
  changes the layer publishes `SettingsChanged`, so cached settings refresh.
- A forge error (rate limit, outage) is recorded as the last error and keeps a queued push.
  The shared effects queue retries after 5 seconds, doubling to 30 minutes, and stops after
  10 attempts. A newer push resets the budget and is tried immediately. An exhausted sync is
  visible under **Engine → Effects** for an owner retry.
- **Agent context.** Beside `axle.toml`, `instructions.md` (the `agent.instructions` text)
  and a `skills/` directory are read at the same commit, and `axle.toml` may declare
  `[[sources]]` and `source:` locks. Each change waits for you, even when the binding trusts
  merges. See [Sources from config files](sources.md#sources-from-config-files).
- Unbinding is not built yet.

#### A project's own repo

Each project whose key is a GitHub repository (`github.com/<owner>/<name>`) has its
`.axle/config.toml` read from that repository's default branch, with the GitHub App token the
workspace sync uses. No binding is needed: the project key names the repo.

- **Sync.** A `push` webhook for the repo's default branch queues a read of every project in
  that repo, and the same background job reads its head within 30 seconds. Every hour (on
  the engine's reconcile interval while webhooks are unhealthy) each project is read again.
  One sync runs at a time per project, and its write is fenced by its lease.
- **What is read.** `.axle/config.toml`, the presets under `.axle/presets/` and the skills
  under `.axle/skills/`, at the same commit. The checks, the approval gates (gated keys,
  `[[sources]]`, `[context]` disables) and the workspace's `lock` are the same as for
  `axle.toml`; a repo file's gated keys never apply without you.
- **A missing file** means the project has no file config: the layer is replaced by an empty
  file, so its values clear (a gated value through a pending change, like any edit). A project
  that never had a file stores nothing.
- **A file that fails a check** is refused whole and the last good one stays; Settings lists it
  under **Config files** with its reasons and commit.
- If the server cannot resolve or read a project repository, the read is retried with the
  effects queue's backoff (kind `project_config_sync`) and, after 10 attempts, shows under
  **Engine → Effects**. When a last good project config is still in force, project Settings
  reports that Axle cannot currently read the repository, suggests checking GitHub App access,
  names the retained commit and shows the forge error. A not-found or permission response does
  not by itself prove that App access was revoked. A readable repository with no
  `.axle/config.toml` clears the project file layer and does not show an access warning.
- A monorepo key (`github.com/acme/mono/web`) reads the repo-root `.axle/config.toml`, like
  every other project in that repo.

Before pushing a config change, run `axl config validate [path]` to check it against the
server's registered settings and project-specific references. The default path is
`axle.toml`; pass a path named `config.toml` to validate a project file. Project-independent
repo settings can be checked before the project is registered; schedules that name standing
jobs require the project to exist on the server.

#### Task worktrees (`.worktreeinclude`, `[worktree]`)

[`axl worktree add`](cli.md#axl-worktree-add) reads two repo-local inputs from the checkout
it runs in. They are machine-side only: the server checks a `[worktree]` table when it reads
`.axle/config.toml` (a bad one refuses the file like any other error) but never turns it into
settings, so nothing here shows on the Settings page or syncs to other projects.

- **`.worktreeinclude`** at the repository root: one gitignore-style pattern per line (`#`
  comments and blank lines skipped). A new worktree gets a copy of each file that matches a
  pattern **and** is ignored by git in this checkout. Tracked files and untracked files git
  does not ignore are never copied, nor is a file that is no longer ignored in the new
  worktree.
- **`.axle/config.toml`**:

```toml
version = 1

[worktree]
include = [".env.local", "config/*.secret.json"]   # more .worktreeinclude patterns
shared_dirs = ["node_modules", "target"]           # symlinked, not copied

[worktree.cleanup]
idle_days = 14   # optional; unset (the default) turns idle cleanup off
```

| Key | Rule |
|---|---|
| `worktree.include` | Patterns added to `.worktreeinclude`'s, same syntax. |
| `worktree.shared_dirs` | Directories relative to the repository root. Each must be a real directory (not a symlink) that git ignores; the new worktree gets a symlink to this checkout's copy. One that does not exist yet is skipped with a note. Use an ignore pattern without a trailing `/` (`node_modules`, not `node_modules/`): git does not match a symlink against a directory pattern, so `axl worktree add` warns that the link would show as untracked. |
| `worktree.cleanup.idle_days` | At least 1. [`axl worktree cleanup`](cli.md#axl-worktree-cleanup) also removes a worktree whose task is not done after this many days without activity (the newest of the task's last change, the branch's last commit and when the worktree was made). Unset (the default) turns idle cleanup off: only done or merged work is removed. |

Every path and pattern is checked before anything is created, and any problem refuses the
whole command: a pattern or directory naming `..` or `.git`, an absolute shared directory, a
selected file or shared directory that is a symlink or resolves outside the repository, and
unknown keys under `[worktree]`.

#### Open a pull request from Settings

Settings › **Config repo** can prepare a change to a setting that config files allow. Axle
reads `axle.toml` from the bound branch, preserves the rest of the file, validates the
proposed config and shows the repository, path, base branch and diff. The separate **Open
PR as Axle App** action creates a branch and pull request; it does not save the setting in
Axle's local settings table. Axle mints a short-lived GitHub App token for the bound
repository with metadata read, contents write and pull requests write. The API writes only
`axle.toml` (or `.axle/config.toml` for the project config path); GitHub's contents
permission itself remains repository-wide. If the config branch changes after preview,
Axle asks for a fresh preview. The PR is authored by the Axle GitHub App.

#### Update PRs for sources that follow a ref

A `[[sources]]` entry in `axle.toml` or `.axle/config.toml` that names a `ref` next to its
`rev` gets an update pull request when the ref moves. Hourly (and once when the server starts),
Axle resolves each such ref; when its head is not the entry's `rev`, it opens a pull request in
the repo that holds the file, against the branch the file is read from, on a branch
`axle/bump-<owner>--<repo>-<file hash>-<short commit>`, titled `chore(axle): bump <owner/repo> to <short
commit>`. The PR changes only that entry's `rev` line and links the compare view. Merging it
syncs like any other change to the file (an owner approval in **Needs you**); Axle never serves
a commit the file does not name. While the file on the branch names another `ref` or `rev`
than the applied one (a change waiting for approval), the entry is skipped until it catches up.

- At most one update PR is open per entry: once the PR for a newer head opens, the older
  one is closed and its branch deleted. Closing the PR yourself declines that commit; the next
  head opens a new one.
- The write uses the same short-lived App token as **Open PR as Axle App** (metadata read,
  contents write, pull requests write on that repo). Without one, nothing is opened and
  `axl sources list` and the Agent context page say the ref is ahead and Axle can't open a PR.
- Only the server that holds the leader lease polls, and keeps what it found in memory. With
  several replicas, another replica finds the open PR on GitHub by its branch name (one list of
  the file repo's open PRs, kept for 5 minutes, a PR or none). If that read fails or times out,
  it shows "follows `<ref>`" without a PR number until the next read. It shows only the open
  PR, not the warning that Axle can't write there.

### Fleets

Fleet runs read these settings (Settings page, **Work and wake-ups** section):

| Key | Values | What it does |
|---|---|---|
| `fleet.default_harness` | `claude-code` or `codex`, per project | The harness **Run on fleet** starts when none is picked. |
| `fleet.node` | A node name, blank for any (the default), per project | The node **Run on fleet** places the project's runs on. A node typed into the form wins. See [placement](fleets.md#placement-which-node-takes-a-run). |
| `fleet.labels` | A list of labels, default `[]`, per project | Labels a node must carry to run the project's runs, such as `["arm64", "executor:docker"]`. Labels typed into the form win. |
| `fleet.auto_dispatch` | `true` or `false`, default `false`, per project | When autonomy (`pickup` or `chain`) offers a sitting task and no idle session can take it, queue a fleet run on `fleet.default_harness` instead. Autonomy's own gates still apply; see [Automatic dispatch](fleets.md#automatic-dispatch). |
| `fleet.max_runtime_minutes` | 10 to 1440, default 120, per project | A run past it is stopped as `timed_out` (not retried). Its run token expires 15 minutes later. |
| `fleet.max_retries` | 0 to 5, default 1, per project | How often a `lost` run (its node stopped heartbeating for 2 minutes) is queued again, capped at two retries (three attempts total) per chain. |
| `fleet.unclaimed_alert_minutes` | 1 to 1440, default 10, per project | How long a queued run waits for a node before Needs you says why. |
| `fleet.keep_workdir_hours` | 0 to 720, default 24 | How long a node keeps a finished run's clone. |
| `fleet.log_retention_days` | 1 to 365, default 14 | How long run logs are kept; the scheduler prunes them hourly. |

Fleet provider credentials are API keys sealed with `AXL_SECRET_KEY`. A key can be bound to
a provider and supported harness, optionally on one tenant node, and is fetched once by a
claimed run while its lease is live. Credential values are write-only; listings show
metadata only. Consumer subscription sign-in remains inside the unmodified harness on the
tenant's node. Axle does not read, store, refresh, proxy, relay or upload Claude.ai
subscription credentials, and its sign-in guidance never collects browser or device-login
output. See [Fleet credentials](fleets.md#provider-credentials-and-subscription-sign-in).

A node's own settings live in its `~/.axl/node.toml`, not in the server's settings: see
[`node.toml`](fleets.md#nodetoml). Its `executor` table, `[docker]` or `[k8s]`, says where
each run runs. `[k8s]` takes `namespace` (required), `image` (default
`ghcr.io/reyemtech/axle-runner:<the node's axl version>`), `context`, `server_url`
(https off loopback: the pod fetches its API key), the limits `cpu`, `memory`,
`ephemeral_storage` (defaults `2`, `4Gi`, `20Gi`), `workdir_size` (default `10Gi`),
`runtime_class` and `active_deadline_secs` (default 8 hours); see
[Kubernetes](fleets.md#kubernetes).
`[harness.claude-code]` and `[harness.codex]` take `account = "<name>"`, which pins a local
or recipe node's runs to that account (see [Accounts](fleets.md#accounts)).

Follow-ups on a task a fleet run held queue a `followup` run by themselves; they have no
setting of their own (see [Follow-ups on a fleet run's task](delivery.md#follow-ups-on-a-fleet-runs-task)).

A run's GitHub token is an App installation token only when `AXL_SECRET_KEY` is set (the token
is sealed so it can be revoked after a restart); otherwise runs use the node machine's own git
and `gh` credentials.

### Agent instructions

`agent.instructions` is text every agent session receives (see
[Agent context](concepts.md#agent-context)). Set it on your defaults for every project, and
on a project for that project; a project's text is added after yours, it does not replace
it. Each layer holds at most 4,000 bytes (UTF-8); blank, the default, adds nothing. It works
on SQLite and needs no repository.

### Agent context source updates

`axl serve` polls each [agent context source](sources.md) hourly with one conditional
`commits` read of its ref (an unmoved ref is a free 304). Its policy decides what a new commit
does; the commit a source serves changes only as below.

| Key | Values | What it does |
|---|---|---|
| `sources.trusted_owners` | A list of GitHub owners, default `[]`, your defaults only, gated | Sources owned by one of these (and the official marketplace) may use the `auto` policy. |
| `registry.official` | `on` (default) or `off`, your defaults only, gated, lockable | `on`: every workspace subscribes to the official marketplace; nothing from it is served or installed until you approve its pinned commit. `off`: it is not subscribed, and an unapproved subscription to it is removed. See [The official marketplace](sources.md#the-official-marketplace). |
| `registry.official_repo` | `owner/repo`, default `ReyemTech/axle-plugins`, your defaults only, gated, lockable | The repository treated as the official marketplace, labelled **official**; every other source and registry is labelled **untrusted**. |

- `pin`: not polled; nothing changes.
- `review`: when files under the source's path changed, **Needs you** shows one
  **Review source update** card per source, with the changed files (the change keeps each
  file's diff). A newer commit replaces the open card. **Approve** serves the new commit;
  **Reject** keeps the old one, and that commit does not ask again.
- `auto`: the update serves at once and **Needs you** shows **Changed without review**, with
  **Keep update** and **Revert**. It falls back to `review` when the owner is not trusted, the
  source is in `install` mode, the update adds a skill, changes anything but markdown (a
  script, a manifest, `marketplace.json`), touches an `always` skill, has files that could
  not be read, or the served commit's install card is waiting or was rejected (the official
  marketplace also waits until its pinned commit is approved). The card lists the reason.
- A repository that answers 404, 410 or a redirect (deleted, renamed or transferred) keeps
  its snapshot: the source is set to `pin`, and a card asks to follow it again (**Approve**
  restores its policy; **Reject** leaves it pinned).

### Knowledge embeddings

`knowledge_list` searches a project's [knowledge](concepts.md#knowledge) by keyword.
Embeddings add search by meaning: a worker job embeds each note and doc with a provider you
choose, and a `query` is then matched by cosine similarity over the project's notes as well
as by keyword. A note is embedded from its title and body; a doc from its title and the
first 2,000 characters of its body, so search by meaning sees a doc's opening and keyword
search sees all of it. They are **off by
default**; nothing is installed or downloaded. Keys are owner-only settings:

| Key | Values | Default |
|---|---|---|
| `knowledge.embeddings_provider` | `off`, `openai` (any OpenAI-compatible `POST /v1/embeddings`: OpenAI, OpenRouter, Hugging Face TEI), `bedrock` (AWS Bedrock InvokeModel with access keys) | `off` |
| `knowledge.embeddings_endpoint` | the base URL, or `auto`: `https://api.openai.com` for `openai`, `https://bedrock-runtime.<region>.amazonaws.com` for `bedrock` | `auto` |
| `knowledge.embeddings_model` | the model id, or `auto`: `text-embedding-3-small` for `openai`, `amazon.titan-embed-text-v2:0` for `bedrock` (Titan and Cohere `cohere.embed-*` models work) | `auto` |
| `knowledge.embeddings_region` | the AWS region (`bedrock` only) | `us-east-1` |

The built-in defaults of the provider, endpoint and model come from
`AXL_KNOWLEDGE_EMBEDDINGS_PROVIDER`, `AXL_KNOWLEDGE_EMBEDDINGS_ENDPOINT` and
`AXL_KNOWLEDGE_EMBEDDINGS_MODEL`.

The provider's key is stored sealed with `AXL_SECRET_KEY`, as GitHub credentials are, and is
never shown back, logged or put in an event. Store or replace it as the owner (the admin
secret, or an owner grant); the answer says only that it was stored. The route keeps its
`findings` path:

```sh
# OpenAI, OpenRouter or TEI (local TEI needs no key)
curl -X PUT -H "X-Axl-Admin-Secret: $AXL_ADMIN_SECRET" -H 'content-type: application/json' \
  --data @key.json "$AXL_URL/v1/admin/findings/embeddings/openai/key"    # {"api_key": "sk-…"}
# AWS Bedrock (an IAM user with bedrock:InvokeModel on the model)
curl -X PUT -H "X-Axl-Admin-Secret: $AXL_ADMIN_SECRET" -H 'content-type: application/json' \
  --data @key.json "$AXL_URL/v1/admin/findings/embeddings/bedrock/key"   # {"access_key_id": "AKIA…", "secret_access_key": "…"}
# Remove it
curl -X DELETE -H "X-Axl-Admin-Secret: $AXL_ADMIN_SECRET" "$AXL_URL/v1/admin/findings/embeddings/openai/key"
```

Examples: OpenRouter is `openai` with endpoint `https://openrouter.ai/api` and a model such
as `openai/text-embedding-3-small`; a TEI container is `openai` with endpoint
`http://tei:8080` and its model id.

**Helm.** The chart deploys TEI by default (`embeddings.enabled`, CPU image, model
`BAAI/bge-small-en-v1.5`) as `<fullname>-embeddings` on port 8080; set
`embeddings.enabled=false` to leave it out, or `embeddings.externalEndpoint` to use your own.
The chart sets the provider, endpoint and model as editable built-in defaults (source `default`); stored settings override them. Local TEI requires no stored placeholder key. See the [chart README](../deploy/helm/axle/README.md#knowledge-embeddings-embeddings).

Every 30 seconds the worker embeds new and changed notes in batches of 32, each vector
tagged with its provider, model and dimension; `knowledge_post` never waits for it. Changing
the provider or model re-embeds every note in the background; until a note has a vector of
the current model it is matched by keyword only. When the provider fails, the job backs off
(30 seconds, doubling to 30 minutes) and search uses keywords alone meanwhile; a query also
falls back to keywords when the provider takes more than 3 seconds, and a query the provider
does not answer (no reply, a server error, a refused key) starts the same backoff. With nothing to embed, the job checks a healthy provider every 5
minutes with a one-word request. A note the provider refuses on its own (too long for the
model, say) is marked and matched by keyword until its text changes, so it never holds up
the others. With several worker replicas, one at a time embeds a scope's notes. A note
matches by meaning from a cosine similarity of 0.3; models whose unrelated texts score
higher than that (older ones such as `text-embedding-ada-002`) match too broadly. The Engine's Health tab
shows **Knowledge embeddings**: off, on (with the model), or unreachable (or rejected) since
when. Settings take effect at the next run, without a restart.

### GitHub budget share

`delivery.github_budget_percent` (per project, 1 to 100, default **60**) is the share of each
GitHub credential's rate budget the delivery engine may spend per rate-limit window: a
percent of what GitHub reports left when the window starts, for GraphQL and REST each. Once
it is spent, that credential's reads wait for GitHub's reset (`budget_capped` on the Engine
page), and the rest of the window is left to other tools that use the same credential. Raise
it when Axle is the only thing using the credential; lower it when other tools share it.

A budget belongs to a credential, and one credential (an App installation, a stored or env
token) serves the repositories of several projects. A credential's percent is the **lowest**
among the projects whose repositories it served last (each project's own override, else your
defaults, else 60). A project reads its own repository (with delivery stages) and the
repositories of PRs its tasks link; a project no App installation sees any more reads
none. A repository no project reads counts with your defaults, and so does a credential
that has served nothing yet. The lowest wins so a project
that asks the engine to leave more of a shared budget gets it, whatever its neighbours set.
The engine re-reads the setting on each pass (settings are cached for up to 30 seconds) and
applies it from the next request, mid-window too, without a restart. A raised share does
not wake work it already capped: those repositories resume at GitHub's window reset (at most
an hour). The Engine page's **Budget** table shows each credential's percent and where it
comes from.

**New tasks wake agents.** `work.wake_on_new_task` (per project, on by default) makes a new
open task that nobody is routed to wake every live session that may claim it, except its
creator's; busy sessions get it when their turn ends, and the first claim wins (see
[new tasks](concepts.md#new-tasks)). Turn it off for a project whose agents should only pull
work.

### PR follow-ups

`work.share_followups` (per project, on by default) lets a fix a task's PR needs (review
feedback, failing CI, a conflict, a restack) become a subtask any eligible agent of the
project may claim, once the PR holds all of the task's work and its owner has been busy, quiet
or offline for `work.followup_owner_grace` minutes (per project, 1 to 240, default 5). The
owner is still noted and woken; an idle owner gets no subtask. See
[Follow-ups any agent can claim](delivery.md#follow-ups-any-agent-can-claim).

`work.task_nesting_limit` (per project, 1 to 16, default 4) limits the depth of agent-created
task trees. Only the owner may raise it. Harness subagent delegations are separate and are
not counted against this task nesting limit.

**Needs you stays for what you can act on.** Axle's own notes to a task's agent (its PR
conflicts with the base, CI fails, a review sends it back to claimed) stay in the task's thread
and wake the agent; they never make a Needs you card, whatever
`needs_you.min_importance` says. Two open PRs that change the same files no longer send you a
message either. PR conflicts and overlaps that last get a card instead:
`needs_you.conflict_after_hours` (per project, 0 to 168; 0 never) is how long a
claimed or delivering task's open PR may conflict with its base ("PR #12 has conflicted with
main for 7h"), or two open PRs may change the same files ("PR #12 and PR #13 change the same
files"), before Needs you shows it. When it is not set for the project or as your default,
conflicts and overlaps follow `needs_you.escalate_after_hours` instead. The card goes away when the conflict clears, or when one
of the PRs merges or closes or they stop sharing files. Overlap messages already in your
inbox stay there.

**Agent problems wait a grace period; decisions do not.** `needs_you.escalate_after_hours`
(per project, 0 to 168, default 6; 0 shows them at once) is how long an agent-side problem
lasts before Needs you shows it: CI failing, a PR closed unmerged or merged elsewhere, a PR
conflict or overlap (unless `needs_you.conflict_after_hours` is set), and a review of a task
an agent created. A task whose every PR closed unmerged waits a fixed hour instead
([stuck delivery](delivery.md#stuck-delivery)). The agent is told at once either way. Decisions (plans, work requests,
tasks blocked on you, no progress, replies, handoffs, the review cap, a review of a task you
created) always show at once, and a stalled agent shows after `work.stall_minutes` with no
extra wait. The time counts from when the problem started, so a card that shows reads how
long it has really waited; see [Needs you](web-ui.md#decisions-and-problems).

Structured questions on tasks waiting for you can be marked stale visually after
`needs_you.question_stale_days` (per project, `3`, `5`, `7`, `14` or `never`; default `never`).
This only marks an unanswered question in Needs you. Axle does not send a reminder or change the
task because time passed.

### Merge-queue history

Axle records merge-queue events (groups formed, merged, invalidated, and PRs dequeued with
GitHub's reason) as they arrive, for the merge-queue numbers in
[Process metrics](process-metrics.md#velocity-and-feature-flow). Nothing configures it.
The history starts at the upgrade that added it: GitHub keeps no queue history Axle could
backfill. It needs the `merge_group` webhook event and a credential that can read merge
queues, as the merge queue features already do.

### Fixed in this release

These are not configurable yet:

| Setting | Value |
|---|---|
| Task lease | 15 minutes |
| Heartbeat renewal stops after no tool call for (every `axl hook` event counts as one) | 2 hours |
| Heartbeat renewal with recent activity in a task's local worktree stops after | 6 hours without a tool call (the bridge checks `HEAD`, `index` and `logs/HEAD` every 5 minutes) |
| A delegation reads as `quiet` after no activity for | 5 minutes (it shows in Needs you as stalled after the project's `work.stall_minutes`, a setting, unless its task is done or cancelled or its task's PR merged or closed) |
| A delegation's brief | 64 KB |
| Delegations listed per task in a resume block | 5 (open ones first) |
| A session is stale after no heartbeat for | 90 seconds |
| Bridge heartbeat interval | 30 seconds |
| A session's presence is written at most every | 30 seconds; on Postgres, half the stale window (45 seconds), so a bridge writes every other beat |
| An unchanged heartbeat report (turn state, wake channel, pane) is written again after | every beat on SQLite; on Postgres, 5 minutes (a change is written at once) |
| Message or task body | 64 KB |
| Subject or task title | 200 characters |
| UI session lifetime | 12 hours |
| UI session cookie name | `axl_ui_` plus 8 hex digits from `AXL_BIND` and `AXL_PUBLIC_URL` |
| UI login attempts | 10 per minute per client IP |
| Enrollment and device-login requests | 10 per minute per client IP |
| One-time code lifetime | 15 minutes, single use |
| Device login lifetime | 10 minutes, polled every 7 seconds |
| Peer and task wakes per session | 1 per minute and 30 per hour; human mail is exempt |
| Peer and task wakes of one session about the same task | 1 per 5 minutes (human mail skips this gap and the session caps; a held wake is deferred, not dropped) |
| A woken session's reservation (time to claim) | 2 minutes |
| A session counts as idle after reporting idle for | 5 seconds |
| Wake ticker (expire reservations, place queued work) | every 15 seconds; on Postgres an idle pass is one read (`wake_tick_due`) |
| Handoff ticker | every 15 seconds; on Postgres an idle pass is one read (`handoff_tick_due`) |
| Event relay's outbox poll | every 1.5 seconds on SQLite, and on Postgres while `LISTEN` is down; every 30 seconds on Postgres while `LISTEN` is connected (each `NOTIFY` triggers an immediate read) |
| One wake delivered to a harness by the bridge (reported once, never retried) | 30 seconds |
| Bridge re-checks its wake channel (Claude Code inbox socket) | every heartbeat while not wakeable, and on each reconnect |

The bridge reads Claude Code's `CLAUDE_CODE_MESSAGING_SOCKET` and
`CLAUDE_CODE_MESSAGING_TOKEN` through the hooks, which copy them to
`~/.axl/sessions/<pid>.wake.json` (0600). There is nothing to configure, and Axle never
changes Claude Code's `crossSessionInbound` setting; see
[Claude Code: waking an idle session](harnesses/claude-code.md#waking-an-idle-session).

### Prices

A project may also approve a [registry price pack](extensions.md#project-packs). It
uses the file format below and overlays the server's table for that project only.

The server prices each reported usage record at API rates, in USD per million tokens, from a
built-in table (version printed at start: `axl: prices: 2026-11-28, N models`). A model the
table does not know gets no price: it shows its tokens and "no price". Point
`AXL_PRICES_FILE` at a file to add models or change prices; the start-up line then ends with
`(+ <file>)`. Stored records keep their cost until `axl usage reprice` recomputes it
([CLI](cli.md#server-and-tokens)).

```toml
version = "2026-12-01"          # required; becomes part of each record's price_ref

[[model]]
id = "claude-opus-5-5"          # required; matches this exact model id
match = ["claude-opus-5-5-*"]   # optional globs; * matches any run of characters
input = 4.00                    # required, USD per million tokens
output = 20.00                  # required
cache_write_5m = 5.00           # optional; defaults to input
cache_write_1h = 8.00           # optional; defaults to cache_write_5m
cache_read = 0.20               # optional; defaults to input
fast = { input = 8.00, output = 40.00 }   # optional; prices for records with speed "fast"
long_context = { above = 200000, input = 8.00, output = 30.00 }   # optional
```

- **Merge by `id`.** An entry whose `id` is already in the built-in table replaces it
  entirely; a new `id` is added. Entries you leave out keep the built-in price.
- **Matching.** A record's model is matched against exact `id`s first, then against the
  `match` globs, the longest glob winning. An override glob of the same length as a built-in
  one loses the tie, because built-ins are listed first: give the entry an exact `id` or a
  longer glob.
- **`fast` and `long_context`** overlay only the prices they name. `long_context.above`
  compares the record's input plus cache tokens (`input`, both cache writes and `cache_read`).
- **`reasoning` tokens are never priced** on their own: they are already part of `output`.
- **`cost_micros`** is `round(sum(tokens × price))` in micro-USD, stored with the record.
- **`price_ref`** records where the price came from, for example
  `builtin:2026-11-28#claude-opus-5-5` or `file:2026-12-01#claude-opus-5-5`.
- **A bad file stops the server at start**, naming the file and line (an unknown key, a
  negative price, a duplicate `id`, a missing `version`). Nothing is half-loaded.

Changing prices does not change the cost of records already stored.

### Metrics

Set `AXL_METRICS_BIND` (for example `0.0.0.0:9420`) and the server opens a second listener
that answers only `GET /metrics`, in [OpenMetrics](https://openmetrics.io/) text
(`Content-Type: application/openmetrics-text; version=1.0.0`). Everything else on that port
is `404`, and `/metrics` does not exist on the main port. The start-up log names the address
(`axl: metrics: http://0.0.0.0:9420/metrics`) or says `axl: metrics: off`. The listener
stops with the server.

Under `axl serve` with role `all` (a web and a worker child process), the web child's
`/metrics` also carries the worker child's series, which it reads from the worker's probe
port: every sample then has a `role` label, `web` or `worker`, so a query that sums over a
family (`sum by (route)`, `sum by (le)`) is unchanged. `AXL_WORKER_METRICS_BIND` gives the
worker its own listener instead.

The endpoint has no authentication, so only the scraper should reach it: a cluster-internal
Service port, a private network or a loopback bind with a local agent. Never route it through
the public ingress. See [Security: metrics](security.md#metrics).

[Monitoring](monitoring.md) covers scraping, the Helm chart's alert rules and their
runbooks, and the Grafana dashboard.

Every name starts `axl_`; counters end `_total`. Label values come from fixed sets, so the
number of series stays small. The one exception is `axl_account_limit_used_percent`, whose
`host`, `harness` and `account` grow with the machines and harness logins you enrol.

The leader exposes the gauges for stored state (tasks, the wake queue, sessions, handoffs,
delegations, rate limits, the owner's unread messages) and the table row counts. Prometheus
scrapes reuse the stored-state readings for 15 seconds and the table counts for 50 seconds.
Every replica exposes process metrics, including pool connections, the SQLite WAL size, and the process's resident memory and open descriptors,
which are read at every scrape without a query. If a database read fails, the scrape still
answers `200` with its last readings and `axl_scrape_errors_total` goes up by one.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `axl_build_info` | gauge (info), always `1` | `version` | The running `axl` version. |
| `axl_leader` | gauge | | `1` on the replica running the background loops, `0` on other replicas. |
| `axl_wakes_total` | counter | `trigger`, `outcome` | Wake attempts logged: what caused each (`human_post`, `peer_post`, `queue`, `ci_failing`, `autonomy_resume`, `handoff_continue`, …) and how it turned out (`sent`, `delivered`, `claimed`, `expired`, `failed`, `held`, `refused`, `skipped`, `deferred`). A pair appears after its first attempt. |
| `axl_sse_subscribers` | gauge | `stream` (`ui`, `v1`) | Open event streams: web UI pages (`/ui/live`) and agent bridges (`/v1/events`). |
| `axl_tasks` | gauge | `status` (`requested`, `open`, `planning`, `claimed`, `blocked`, `review`, `delivering`, `done`, `cancelled`) | Tasks by status, every project. |
| `axl_wake_queue_depth` | gauge | | Tasks waiting for a wake to hand them to a session: sanctioned, open (or with an expired lease), not already being offered, and not a parent whose every subtask is delivering, merged or done. |
| `axl_pending_wakes` | gauge | | Wakes held back until their session can take them. |
| `axl_sessions_live` | gauge | | Sessions with a heartbeat within the presence window (90 s). |
| `axl_handoffs` | gauge | `state` (`requested`, `composing`, `saved`, `resetting`, `awaiting_clear`, `consumed`, `cancelled`, `expired`) | Session handoffs: every live one, plus finished ones (`consumed`, `cancelled`, `expired`) changed in the last 24 hours. |
| `axl_delegations_open` | gauge | `status` (`active`, `quiet`, `lost`) | Open subagent delegations: `quiet` is active with no activity for 5 minutes, `lost` was left open when its session resumed, or you released it. |
| `axl_account_limit_used_percent` | gauge | `host`, `harness`, `account`, `window_minutes` | The latest reported use of each harness login's rate-limit window, `0`–`100`. `account` is the stored hash of the harness's account id (or `default`), never the id itself. A window leaves the output when its reading is swept. |
| `axl_human_unread` | gauge | | Unread messages in your inbox. |
| `axl_scrape_errors_total` | counter | | Database reads for the gauges above that failed during a scrape. |
| `axl_autonomy_held_tasks` | gauge | `reason` (`off`, `wake_paused`, `quiet_hours`, `api_budget`, `api_budget_all`, `api_unpriced`, `host_busy`, `caps`, `plan_submitted`, `review_cap`, `ci_pending`, `subagent_working`, `owner_offline`, `limit`, `no_reading`, `unknown_billing`, `ambiguous_account`) | Tasks the last autonomy pass (every 30 s) did not move, by the hold that stopped each: a project gate (wake-ups paused, quiet hours) counts every `claimed` and `planning` task of the project; otherwise the first task or session gate that held it. Each pass replaces the previous values. A task waiting on its idle time, or whose session is mid-turn, is not held. |
| `axl_autonomy_actions_total` | counter | `action` (`nudged`, `blocked`, `routed`) | What autonomy passes did: resume nudges sent, tasks blocked on you by a custom lifecycle policy (the built-in one never blocks), open tasks routed to a session. |
| `axl_handoff_transitions_total` | counter | `to` (the `axl_handoffs` states) | Session handoffs moved to a state, by that state. A new request (`requested`) is not a move. |
| `axl_job_restarts_total` | counter | `job` (a background job or event subscriber's name, such as `handoff` or `forge-webhook-prune`) | Restarts of a supervised background job or event subscriber after it failed or panicked (it is restarted after 1 s, doubling to 60 s). A name appears after its first restart. |
| `axl_github_requests_total` | counter | `result` (`sent`, `not_modified`) | Conditional GitHub reads the GitHub client (Merge PR) sent: `not_modified` is a `304` (free against the rate limit), `sent` any other answer. |
| `axl_github_request_seconds` | histogram | `endpoint` | Time each GitHub API request took until its response headers, in the `axl_http_request_seconds` buckets. `endpoint` is a closed set named at each send site, never a URL: `graphql` and `rest` (the delivery engine's reads), `app_token` (a GitHub App installation token mint), and the GitHub client's `rest_get`, `graphql`, `close_issue`, `link_issue`, `retarget`, `labels`, `stack`, `comment`, `status`, `review`, `merge_async`, `merge_result` and `merge_sync`. |
| `axl_webhook_process_seconds` | histogram | `result` | Time from a forge webhook delivery's receipt to each settle of its queued work, in buckets from 0.1 s to an hour. `result` is `done`, `retry` (failed, tried again after a backoff) or `dead` (failed 8 times, given up). |
| `axl_github_rate_limit_remaining` | gauge | | GitHub's `x-ratelimit-remaining` on the GitHub client's last response that carried it (Merge PR and the engine's writes). Absent until the first one. |
| `axl_store_query_seconds` | histogram, buckets 0.5 ms, 1 ms, 2.5 ms, 10 ms, 25 ms, 50 ms, 100 ms, 250 ms, 1 s, 2.5 s | `method` (a `Store` method name, such as `claim_task` or `metrics_counts`) | How long each database operation took, failed ones included. Settings and a machine's `account_limits` served from the server's short-lived cache are not database operations and are not counted. A method appears after its first call. With about 190 methods × 10 buckets (plus `+Inf`, `_sum` and `_count`), this is the largest family: up to about 2,500 series once every method has run. |
| `axl_http_request_seconds` | histogram, buckets 5 ms, 10 ms, 25 ms, 50 ms, 100 ms, 250 ms, 500 ms, 1 s, 1.5 s, 2.5 s, 5 s, 10 s | `route` (the matched route pattern, such as `/ui/board` or `/ui/tasks/{id}`, never the raw path; `unmatched` for a request no route matched), `method` (`GET`, `POST`, …, else `other`), `status` (the response's status code) | How long each HTTP request took until its response headers were ready (a stream such as `/ui/live` counts until it opens, not while it stays open). Every web UI response (`/ui…`) also carries a `Server-Timing` header with the same total, the summed time of the store calls the request made and their count (`total;dur=84.9, store;dur=84.1;desc="633 calls"`), which a browser's developer tools show per request. |
| `axl_store_calls_per_request` | histogram, buckets 1, 2, 5, 10, 25, 50, 100, 250, 500, 1000 | `route` (as in `axl_http_request_seconds`) | How many store calls each HTTP request made (the count in its `Server-Timing` header). A route whose calls per request climb is reading in a loop. |
| `axl_tick_seconds` | histogram, buckets 1 ms, 5 ms, 25 ms, 100 ms, 500 ms, 2.5 s, 10 s, 30 s | `loop` (`wake`, `autonomy`, `handoff`, `delivery_engine`, `outbox_relay`, `autonomy_snapshot`, `outbox_prune`) | How long each pass of a background job took: the wake ticker (every 15 s), the autonomy pass (every 30 s; a pass skipped because one is still running is not timed), the handoff ticker (every 15 s), a delivery engine tick (a drain of its queue and a rule pass), one read of the event outbox by the relay that hands other replicas' events to this one (every replica, every 1.5 s on SQLite, on each notification on PostgreSQL), one autonomy status snapshot computed and published, and one outbox prune (hourly, when `AXL_OUTBOX_RETENTION_DAYS` is on). A loop appears after its first pass. |
| `axl_tick_errors_total` | counter | `loop` (as in `axl_tick_seconds`) | Background job passes that failed (the error is also logged). Every loop is listed from the start at `0`. A delivery engine tick counts when queueing its work or publishing its activity failed; a GitHub job that failed is retried by the queue and is not a tick error. An autonomy snapshot that was computed but could not be stored counts too: this replica still serves it, other replicas keep the older one. |
| `axl_db_pool_connections` | gauge | `state` (`in_use`, `idle`) | Connections the database pool holds at the scrape: checked out by an operation, or idle. Read from the pool at every scrape, with no query. Their sum stays at or below `AXL_DB_POOL_SIZE` (sqlx's default of 10 when unset); `in_use` at the cap with a rising `axl_db_pool_acquire_seconds` means operations queue for a connection. |
| `axl_db_pool_size` | gauge | | The most connections the database pool opens: `AXL_DB_POOL_SIZE`, or the default when unset. `axl_db_pool_connections{state="in_use"}` divided by it is the pool's saturation. |
| `axl_runtime_worker_threads` | gauge | | Worker threads of this process's async runtime: `AXL_WORKER_THREADS`, or one per CPU core when unset. |
| `axl_db_pool_acquire_seconds` | histogram, buckets 0.1 ms, 0.5 ms, 1 ms, 5 ms, 25 ms, 100 ms, 500 ms, 1 s, 5 s | | How long each database operation waited for a pool connection, before its first statement. It does not include a transaction's `BEGIN`, nor SQLite's wait for its write lock (that shows in `axl_store_query_seconds`). |
| `axl_table_rows` | gauge | `table` (`outbox`, `messages`, `message_recipients`, `task_events`, `wake_attempts`) | Rows in the tables that grow with use. Counted at scrape time at most once every 50 seconds. SQLite counts them; on PostgreSQL it is the statistics collector's live-row estimate (`pg_stat_user_tables.n_live_tup`, every scope, no table scan), which trails writes by a few seconds. |
| `axl_sqlite_wal_bytes` | gauge | | SQLite only: the size of the database's write-ahead log file (`<database>-wal`), read at every scrape. SQLite reuses the file after a checkpoint instead of shrinking it, so it shows the high-water mark; steady growth means checkpoints cannot finish (a long-lived reader). Absent on PostgreSQL and for an in-memory database. |
| `axl_process_resident_memory_bytes` | gauge | | Resident memory (RSS) of this server process, read at every scrape: `/proc/self/statm` on Linux, `proc_pidinfo` on macOS. In a container it is the pod's server process, so the load and soak harness reads it from here. Absent on other systems. |
| `axl_process_open_fds` | gauge | | Open file descriptors of this server process (sockets included), read at every scrape from `/proc/self/fd` on Linux or `/dev/fd` on macOS. Absent on other systems. |

Counters start at zero when the server starts. Example queries:

```promql
# Wakes failing in the last hour, by trigger
sum by (trigger) (increase(axl_wakes_total{outcome="failed"}[1h]))
# No bridge connected
axl_sse_subscribers{stream="v1"} == 0
# Tasks waiting for a session for 30 minutes
min_over_time(axl_wake_queue_depth[30m]) > 0
# A harness login above 90% of a window
axl_account_limit_used_percent > 90
# Slowest web UI routes (95th percentile over 5 minutes)
topk(5, histogram_quantile(0.95, sum by (route, le) (rate(axl_http_request_seconds_bucket{route=~"/ui.*"}[5m]))))
# Slowest store methods (95th percentile over 5 minutes)
topk(5, histogram_quantile(0.95, sum by (method, le) (rate(axl_store_query_seconds_bucket[5m]))))
# Tasks autonomy is holding, by reason
sum by (reason) (axl_autonomy_held_tasks) > 0
# GitHub budget running low
axl_github_rate_limit_remaining < 500
```

### Slow UI requests

A web UI request slower than `AXL_SLOW_REQUEST_MS` (default one second) logs one line, so
`kubectl logs` or `journalctl` show where a slow page spends its time without a metrics
stack:

```text
axl: slow ui request GET /ui/board status=200 total=8312ms store=7904ms calls=812 acquires=812 acquire_wait=3ms outside_store=408ms top=task_events:732/6890ms,list_tasks:13/95ms
```

- `store`, `calls`: the store calls the request made on its own task and their summed time
  (the `store` entry of `Server-Timing`).
- `acquires`, `acquire_wait`: database pool checkouts and their summed wait for a free
  connection. On PostgreSQL each checkout is one transaction, so a call costs its
  statements plus two round trips (`BEGIN` with the scope, then `ROLLBACK` or `COMMIT`).
  A high `acquire_wait` means the pool is exhausted (`AXL_DB_POOL_SIZE`).
- `outside_store`: the rest of the time, spent rendering, on other network calls or waiting
  for the runtime.
- `top`: the store methods that took longest, as `method:calls/summed time`.

## Bridge and hooks (`axl bridge`, `axl hook`)

| Variable | Default | Meaning |
|---|---|---|
| `AXL_TOKEN` | read from `~/.axl/token` (`~/.axl/tokens/<name>` for a named server) | The agent's bearer token. Prefer the file (mode 0600), so the token is not in the harness's environment or config. |
| `AXL_SERVER_URL` | the selected server's URL, else `http://127.0.0.1:7420` | The server's base URL. Used by the bridge; hooks use the URL the bridge recorded in its session file. When a hook's own environment sets `AXL_SERVER_URL`, `AXL_TOKEN` or `AXL_FLEET_RUN`, it uses a session file only if that file's server is the one this environment resolves (`AXL_SERVER_URL`, else the selected server); otherwise it acts as if there were no session, so a token is never sent to another agent's server. A fleet run's hook takes only its own run's session file, on `AXL_SERVER_URL`. |
| `AXL_PROJECT` | from `.axl` or git `origin` | Pin the session's project key. See [projects and identity](concepts.md#projects-and-identity). |
| `AXL_OPENCODE_BIN` | first `opencode` on `PATH` | The `opencode` binary the bridge runs to wake OpenCode chats. See [OpenCode: waking an idle session](harnesses/opencode.md#waking-an-idle-session). |
| `AXL_OPENCODE_SERVER` | unset | Passed as `opencode api --server <url>` when waking OpenCode chats. |
| `AXL_SESSION` | unset | `off` (or `0`, `false`, `no`) makes this run no Axle session: `axl hook` prints and sends nothing, and `axl bridge` registers nothing, writes no session file and answers every tool call with `axle session off`. For one-shot runs such as a local review: `AXL_SESSION=off codex review --base main`. Codex passes MCP servers only a few variables, so its bridge may not see this; it recognises `codex exec` and `codex review` by itself and registers only if the run calls a tool. See [one-shot runs](concepts.md#one-shot-runs-and-session-pruning). |
| `AXL_ACCOUNT` | unset | The named [account](cli.md#axl-account) a session runs on; `axl claude --account` and `axl codex --account` set it, with `CLAUDE_CONFIG_DIR` or `CODEX_HOME`. Unset or `default` is the harness's normal login. Limit readings carry the name to the server, which shows it in the web UI, so pick one that isn't private (`work`, not an address). |
| `AXL_HOST` | `host` in `~/.axl/config.toml`, else the system host name | This machine's name, the host part of every agent label. Read by the bridge and every `axl` command. See [machine names](cli.md#machine-names). |
| `AXL_BRIDGE_AUTO_REEXEC` | on | Set to `off` (or `0`, `false`, `no`) to stop a running bridge from [switching to a newly installed `axl` in place](cli.md#the-bridge-switches-to-a-new-axl-in-place); sessions then keep the old `axl` until they restart. Unix only. |
| `AXL_BRIDGE_SAFETY_POLL_MS` | `300000` | How often the bridge reopens its wake stream and heartbeats although nothing looks wrong, in milliseconds, so a wake lost to a stream that only looked healthy is picked up within this long. The bridge does the same within seconds of the machine waking from sleep, whatever this is. `0` turns the periodic poll off (the check after a sleep stays). See [the bridge re-reads after a sleep](concepts.md). |
| `AXL_BRIDGE_REEXEC_POLL_MS` | `60000` | How often the bridge looks for a new `axl`, in milliseconds. For tests and tuning. |
| `AXL_NO_INSTALL` | unset | Set to `1` (anything but empty, `0`, `false` or `no`) to stop [`axl upgrade`](cli.md#axl-upgrade) from running `axl install --refresh` with the new binary, like `--no-install`. |
| `AXL_RELEASES_URL` | `https://github.com/ReyemTech/axle/releases/latest` | Where the SessionStart hook looks up the latest release (one `HEAD`, the tag read from the redirect, cached a day in `~/.axl/cache/latest-release.json`). `off` never checks the network; a mirror must redirect the same way. |
| `AXL_DELIVERY_URL` | unset | The full URL of a project's [delivery webhook](delivery.md#signed-webhook) (`https://…/hooks/delivery/<id>`). With `AXL_DELIVERY_SECRET`, `axl report` sends a signed webhook instead of using the agent token; set one without the other and `axl report` fails naming the missing one. |
| `AXL_DELIVERY_SECRET` | unset | That webhook's signing secret (`axd_…`), shown once in the project's Delivery panel. Keep it in your CI's secret store. |

`axl login` and `axl install` write `~/.axl/config.toml` (`server_url`, `port`, `host`) and
`~/.axl/token`; see the [CLI reference](cli.md#files-on-the-client). `AXL_SERVER_URL`,
`AXL_TOKEN` and `AXL_HOST` win over both files.

```toml
# ~/.axl/config.toml
server_url = "https://axle.example.com"
host = "MacMini"   # this machine's name; change it with `axl host rename <name>`
```

A config without `host` (an install from before machine names) keeps using the system host
name up to the first `.`, so upgrading never changes an agent's identity. The bridge reads
the name when it starts: after a rename, restart the harnesses.

### Several servers and scopes

`server_url` is the server named `default`, with its token in `~/.axl/token`. More servers
go in `[servers.<name>]` tables, each with its token in `~/.axl/tokens/<name>`, and
`current` names the one in use (absent: `default`). Each server can name the scope its
requests run in: `scope` at the top level for `default`, `scope` in the table for the
others. Absent, requests name no scope, which a token with a single grant accepts.

```toml
# ~/.axl/config.toml
server_url = "http://127.0.0.1:7420"
current = "work"

[servers.work]
url = "https://axl.example.com"
scope = "team"
```

`axl server add|use` and `axl scope use` write these keys; see
[`axl server`](cli.md#axl-server) and [`axl scope`](cli.md#axl-scope). A repository can be
bound to a server and scope in `~/.axl/projects.toml` (`axl scope bind`):

```toml
# ~/.axl/projects.toml
[repos."/Users/me/code/web-app"]
server = "work"
scope = "team"
```

The bridge and the hooks of a session use the server and scope of `--server` / `--scope`
(`axl --server <name> bridge …`), else the binding of the repository the session started in, else
`current`. The bridge resolves them once at start and records them in its session file,
which the hooks read: after `axl server use`, restart the harnesses. `AXL_SERVER_URL` still
replaces the chosen server's URL, and `AXL_TOKEN` its token.

The bridge reads `~/.axl/token` again on each retry, so a token written after the harness
started is picked up within 30 seconds.

### Client and server versions

There is no setting for the version handshake. The oldest client a server accepts is
`MIN_CLIENT` in `src/version.rs`, raised by hand in the release that breaks the protocol; a
client below it is told to run [`axl upgrade`](cli.md#axl-upgrade). See
[Versions](http-api.md#versions).

## `DATABASE_URL`

| Backend | Example | Notes |
|---|---|---|
| SQLite, relative path | `sqlite://./axl.db` | Relative to the server's working directory. |
| SQLite, absolute path | `sqlite:///var/lib/axle/axl.db` | Three slashes before an absolute path. The file is created if missing; its directory must exist. Runs in WAL mode with one writer. |
| Postgres | `postgres://axle:password@db.example.com:5432/axle` | PostgreSQL 15 or later. `postgresql://` works too. Standard libpq-style query parameters such as `?sslmode=require` are accepted. |

The schema is migrated on every start, so `axl migrate` is only needed to migrate without
starting the server (the Helm chart's `migrate` init container runs it on Postgres). Both
print each pending migration as it starts and how long it took. One migrator runs at a time:
another one logs `axl: waiting for another migrator…` and tries again with backoff (on
Postgres without queueing a session in the database; on SQLite it locks the file
`<database>.migrate.lock` next to the database, which may be left in place). `axl serve` answers `/healthz` (and `/readyz`
with 503) while it migrates.

`AXL_DB_POOL_SIZE` applies to the server's runtime pool for either backend. When unset, Axle
keeps SQLx's default of 10 connections; in-memory SQLite always uses one connection so every
operation sees the same database. The Postgres migration pool remains separate. SQLite's
`AXL_SQLITE_BUSY_TIMEOUT_SECS` is applied to each connection and defaults to five seconds.

On Postgres every replica also opens, on demand, up to 8 connections outside
`AXL_DB_POOL_SIZE` for cluster locks (4 for wake routing, 2 for **Merge PR**, 2 for the
knowledge embeddings pass): each routing
or merge holds one while it runs, so replicas serialise them. Count them toward the database's `max_connections` per
replica.

On Postgres, each `all` or `worker` replica uses one dedicated runtime connection outside
`AXL_DB_POOL_SIZE` to elect a leader for its schema. Use a direct Postgres connection or a
session-mode pooler for `DATABASE_URL`. The session advisory lock needs the same backend
session across queries. The leader probes its session and every other replica tries the
lock every 10 seconds, six queries a minute per replica. A replica that finds the lock
free on its first attempt after boot checks its session for five seconds before starting
the wake, retention, autonomy, handoff and GitHub poller loops. If the leader heartbeat
(the `leader_heartbeat` table, which the leader's probe stamps) shows a leader
was alive within the last 12 seconds, it waits until those 12 seconds have passed instead,
so a just-ended leader has stopped first. This compares replica clocks, so keep them in
sync (NTP). A replica that takes over
a lock someone else held waits 13 seconds instead: a previous leader notices a lost
connection within 12 seconds (one poll plus a 2-second timeout) and stops its loops. When
the leader's database session ends, another replica therefore takes over within 13 to 23
seconds. SQLite stays single-replica and runs these loops locally in `all` or `worker`
mode.

Every row belongs to a **scope**. A database starts with one, `default` (its id is a random
UUIDv7 the first migration writes); `axl` serves that one. SQLite holds only it; Postgres
can hold several (each isolated by row-level security, see [Postgres roles](#postgres-roles)),
for programs that embed the store. Tokens
are server-wide and are granted scopes (`axl token scopes|grant|ungrant`, see the
[CLI reference](cli.md#server-and-tokens)). On Postgres the store sets the scope for each
transaction (`axl.scope_id`), and an insert made outside the store without it fails with
`axl.scope_id is not set`. Any other scheme is refused: `unsupported database scheme: mysql`.

### Threads, pool and replicas

`axl serve` logs its sizing at startup, e.g. `axl: worker threads: 8; database pool: max
default, min default, idle timeout default`.

- **Threads are rarely the limit.** Requests spend their time waiting on the database, not
  on the CPU, so the runtime's default of one thread per core is enough. Set
  `AXL_WORKER_THREADS` only to keep a server within a CPU quota smaller than the cores it
  sees (a container limit), or to match the cores a container was given. With role `all`
  the supervisor's `web` and `worker` children each get that many.
- **The pool is the limit.** `axl_db_pool_connections{state="in_use"}` at
  `axl_db_pool_size` with a rising `axl_db_pool_acquire_seconds` means operations queue for
  a connection; raise `AXL_DB_POOL_SIZE` if the database has the connections to spare.
  `AXL_DB_MIN_CONNECTIONS` keeps that many open so a quiet server answers its first
  requests without connecting; `AXL_DB_IDLE_TIMEOUT_SECS` closes the rest sooner (or
  later) than SQLx's ten minutes.
- **JIT is off on runtime connections.** Each connection of the runtime pool runs
  `SET SESSION jit = off` once when it opens. Axle's queries read and write few, small
  rows, so Postgres JIT compilation only adds time: a first inbox read at 4× history took
  464 ms with JIT on (325 ms of it compiling) and 144 ms with it off. Only that pool is
  affected; the migration pool, the cluster-lock connections and the database's own
  `jit` setting are left as they are.
- **Size Postgres per replica.** Each replica (each process, with role `all` supervised)
  opens up to `AXL_DB_POOL_SIZE`, plus one leader connection, one relay listener per scope
  and up to 8 cluster-lock connections. Keep replicas times that sum under the server's
  `max_connections`, less what other clients use.
- **Leave headroom in the pool.** The UI, MCP, `/v1` and forge webhooks share one pool, and
  SQLx's default is 10 connections. A server with several open tabs, agents and webhooks
  needs more: 20–30 is a sound start on Postgres. During a rolling update the old and the
  new pods are connected at once, so check `max_connections` against
  (`AXL_DB_POOL_SIZE` + the extra connections above) × the pods during a rollout.
  Each process computes the top bar's shared counts once at a time, however many tabs ask.
- **Scale with replicas, not processes per pod.** On Postgres add replicas (the chart's
  `replicaCount`, or `autoscaling` with `worker.enabled`): each is a full server behind the
  Service and its pods spread across nodes. There is no mode that runs several servers in
  one pod. SQLite stays one replica.
- **Per-replica limits and counts.** The forge webhook's limit (600 a minute per GitHub App
  or per hook) is kept in each replica's memory, so N replicas take up to N × 600 a minute.
  Its health counts (`/ui/admin`, `axl github status`) are buffered per replica and written
  every 5 seconds and at a graceful shutdown: they lag by up to 5 seconds, and a crash loses
  up to 5 seconds of them.

The chart sets these with `server.workerThreads`, `database.poolSize`,
`database.minConnections` and `database.idleTimeoutSeconds`; each renders only when set.

### Postgres roles

On Postgres every scoped table has **forced row-level security**: a statement sees and writes
only the rows of the scope its transaction set, and one that sets none fails with
`axl.scope_id is not set` (SQLSTATE 42501). Forced means the table owner is subject too. Two
kinds of role are never filtered, so the server checks the `DATABASE_URL` role at start:

- a superuser or a role with `BYPASSRLS`;
- the owner of a table whose row-level security is not forced (for example after someone ran
  `ALTER TABLE … NO FORCE ROW LEVEL SECURITY`).

With such a role the server still serves a database that holds **one** scope (a disabled scope counts, as its rows remain), and
logs `axl: warning: the PostgreSQL role … bypasses row-level security`; it refuses to create a
second scope, and refuses to start on a database that already holds several. A deployment
that has always connected as one owner role keeps working: the owner is filtered by forced
security, so it is not reported unless it is a superuser.

The recommended setup splits the roles, so the serving role cannot lift the policies:

```sql
CREATE ROLE axle_owner LOGIN PASSWORD '…';                  -- owns the schema, migrates
CREATE ROLE axle_app LOGIN PASSWORD '…' NOSUPERUSER NOBYPASSRLS;  -- serves
CREATE DATABASE axle OWNER axle_owner;
```

```sh
AXL_MIGRATE_DATABASE_URL=postgres://axle_owner:…@db.example.com/axle
DATABASE_URL=postgres://axle_app:…@db.example.com/axle
```

At every start the server migrates as `axle_owner`, then grants `axle_app` usage of the
schema, `SELECT, INSERT, UPDATE, DELETE` on its tables, use of its sequences and read-only
access to `_sqlx_migrations`; it serves as `axle_app` and never migrates with it. Both URLs
must reach the same database and schema (`search_path`). Do not make `axle_app` a member of
`axle_owner`: a member can act as the owner and disable the policies.

A row can only reference rows of its own scope: every foreign key to a scoped table includes
`scope_id`, because Postgres checks foreign keys without row-level security. The migration
that validates these keys checks every existing row; if one names another scope's row, the
server does not start and the error names the constraint and the key. Run as an owner that
row-level security applies to, that migration briefly lifts `FORCE` (never committed) and
holds exclusive locks on the tables while it scans them; the server migrates before it
serves, so only other clients of the database wait.

For Helm deployments, store both Postgres URLs in the Kubernetes Secret named by
`database.existingSecret`. Set `database.urlKey` to the key for the serving role's URL and
`database.migrateUrlKey` to the key for the schema owner's URL. The Deployment sets
`AXL_MIGRATE_DATABASE_URL` from that key. When `database.migrateUrlKey` is empty or omitted,
Axle uses `DATABASE_URL` for migrations and serving.

SQLite suits one machine or a single pod with a volume. Use Postgres when you already run
one, or want managed backups. [Back up and restore](deploy/backup.md) covers both, including
why `pg_dump` must run as a superuser or `BYPASSRLS` role.

## UI sign-in

`AXL_UI_AUTH` decides how the human signs in to the web UI. It never affects agents: `/mcp`
and `/v1` always need a bearer token, and `axl token create` needs only `DATABASE_URL`.

| Mode | Behavior |
|---|---|
| `auto` (default) | `trusted-header` if `AXL_TRUSTED_HEADER` is set, else `secret` if `AXL_ADMIN_SECRET` is set, else `none` when bound to a loopback address (`127.0.0.0/8`, `::1`, `localhost`). Bound anywhere else with neither set, the server refuses to start and names the three ways out. |
| `none` | No login page and no log-out: every UI request acts as the human. Allowed off loopback (for a deploy reachable only over a VPN or through an authenticating proxy), with a loud warning at start. Only allowlisted `Host` names are served. |
| `secret` | A login form that checks `AXL_ADMIN_SECRET` (required). |
| `trusted-header` | Requests carrying `AXL_TRUSTED_HEADER` are signed in. The secret login also works when `AXL_ADMIN_SECRET` is set. |

The server prints the mode it chose at start: `axl: UI sign-in: secret`.

In every mode, each POST needs the session's CSRF token and the strict Content Security
Policy applies. See [security](security.md) for what each mode protects against.

### Examples

```sh
# Local: loopback bind, no sign-in (auto)
axl serve

# A shared host behind TLS: secret sign-in
export AXL_ADMIN_SECRET="$(openssl rand -hex 16)"
export AXL_COOKIE_SECURE=true
axl serve --bind 0.0.0.0:7420

# Behind oauth2-proxy, which sets and strips X-Auth-Request-Email
axl serve --bind 0.0.0.0:7420 --trusted-header X-Auth-Request-Email

# A container reachable only over a VPN, browsed as axle.internal.example.com
AXL_UI_AUTH=none AXL_ALLOWED_HOSTS=axle.internal.example.com axl serve --bind 0.0.0.0:7420
```

## Supported scale

What one server carries, measured with the load and soak harness (`examples/soak.rs`, see
[Load and soak test](../CONTRIBUTING.md#load-and-soak-test); it can also drive a staging
server in a cluster, see its remote mode). Each simulated agent is a
session that heartbeats like a bridge, holds an MCP client and an event stream, and makes a
tool call every 1 to 3 seconds (`whoami`, `fetch_inbox`, `ack_messages`, `send_message`, and
`task_create` → `task_claim` → `task_renew` → `task_complete`), which is several times busier
than a real coding agent. Ten agents share a project; every 30 seconds one agent creates 5
open tasks, so the new-task fan-out wakes its project; `work.autonomy` is `pickup`.

**Target:** p95 under 200 ms over every call, no errors or timeouts, new-task wake lag p95
under 2 s (task created → `WakeRequested` frame on the agent's stream), no lost event
frames, and RSS growing under 5% once warm (judged on the 15-minute soaks only; a two-minute
step is all warm-up).

**Limits per machine** (the highest ladder step that met the target on a fresh server, then
a 15-minute soak):

| Machine | SQLite | Postgres | 15-minute soak |
|---|---|---|---|
| Apple M4, 10 cores, 24 GB RAM, macOS 27.2 | **400** agents for short bursts, **150** sustained | **150** agents (250 just misses: p95 213 ms) | SQLite 150 passes, SQLite 250 and 400 drift and fail; Postgres 150 passes |
| Intel N95, 4 cores, 14 GiB RAM, Ubuntu 26.04.1 LTS, NVMe SSD | **50** agents for short bursts; none sustained | **50** agents, borderline sustained | SQLite 50 fails (two runs); Postgres 50 borderline (p95 232 ms) |

Both machines ran a release build of `main` at `dd4c4913`, after v0.1.14, which adds to
[#234](https://github.com/ReyemTech/axle/pull/234) (task events filtered without store
reads) the settings and limits cache ([#236](https://github.com/ReyemTech/axle/pull/236)),
the per-session touch and renewal throttle
([#237](https://github.com/ReyemTech/axle/pull/237)), the token check as a read
([#238](https://github.com/ReyemTech/axle/pull/238)), read-first upserts
([#239](https://github.com/ReyemTech/axle/pull/239)) and outbox retention
([#240](https://github.com/ReyemTech/axle/pull/240)). Every run used default settings and
120 s per step on a fresh server and database. The ladder was 250, 400, 600 on SQLite and
50, 100, 150 on Postgres on the M4 (plus one extra Postgres step at 250, since 150 passed),
and 50, 100, 150, 250 on SQLite and 50, 100, 150 on Postgres on the N95; each stopped at the
first step that missed the target. Each real limit lies somewhere between the last passing
step and the failing one.

Neither machine was idle. The N95 also runs Home Assistant, a media stack and another
agent's builds (load average 2 to 7 on 4 cores). The M4 numbers below come from a second
pass, at a load average of 2 to 6; a first pass, while other agents' dev servers, builds and
databases loaded the machine (load average 5 to 16, about 10 GB of swap in use), failed
SQLite 400 (p95 1,090 ms), Postgres 100 (p95 1,339 ms), and all of its soaks, with stalls of
several seconds in some minutes and normal latency in the others. The build from before these
changes (`62bc4fb9`) failed the same SQLite 150 soak in that window too (p95 1,032 ms), so
those failures say more about the machine than about Axle. Run the harness on a quiet
machine.

**Apple M4** (10 cores, 24 GB RAM, macOS 27.2). The server, the load generator (4 worker
threads) and Postgres 16.15 (in a Docker VM, OrbStack) share it:

| Backend | Agents | Calls/s | p50 ms | p95 ms | p99 ms | Errors + timeouts | Wake lag p95 ms | Event lag p95 ms | RSS at end MB | Open fds | Lost frames | Meets target |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| SQLite | 250 | 171 | 3.4 | 15 | 34 | 0 | 24 | 8 | 194 | 566 | 0 | yes |
| SQLite | **400** | 270 | 6.1 | 90 | 277 | 0 | 361 | 47 | 274 | 923 | 0 | **yes** |
| SQLite | 600 | 329 | 214 | 2,955 | 4,173 | 0 | 3,104 | 478 | 380 | 2,100 | 0 | no: p95, wake lag |
| Postgres | 50 | 34 | 11 | 43 | 62 | 0 | 55 | 19 | 58 | 134 | 0 | yes |
| Postgres | 100 | 68 | 9.2 | 40 | 58 | 0 | 77 | 13 | 83 | 240 | 0 | yes |
| Postgres | **150** | 102 | 9.1 | 44 | 112 | 0 | 218 | 14 | 109 | 354 | 0 | **yes** |
| Postgres | 250 (extra) | 167 | 17 | 213 | 915 | 0 | 681 | 98 | 163 | 620 | 0 | no: p95 |

At SQLite 600 the server held all 10 pool connections (mean pool wait 11 ms) and ran at
about 350% CPU. At Postgres 250 it ran at about 53% CPU with the pool mostly idle, so it
waits on the database rather than computing.

**Intel N95 mini-PC** (4 cores and threads, 14 GiB RAM, Ubuntu 26.04.1 LTS, kernel 7.0,
512 GB NVMe SSD), Postgres 16.16 in Docker on the same box:

| Backend | Agents | Calls/s | p50 ms | p95 ms | p99 ms | Errors + timeouts | Wake lag p95 ms | Event lag p95 ms | RSS MB | Open fds | Lost frames | Meets target |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---|
| SQLite | **50** | 34 | 9.4 | 72 | 192 | 0 | 82 | 30 | 51 → 88 | 158 | 0 | **yes** |
| SQLite | 100 | 67 | 14 | 319 | 1,309 | 0 | 1,147 | 112 | 56 → 114 | 292 | 0 | no: p95 |
| Postgres | **50** | 34 | 19 | 89 | 128 | 0 | 136 | 34 | 40 → 56 | 139 | 0 | **yes** |
| Postgres | 100 | 67 | 31 | 305 | 892 | 0 | 945 | 94 | 46 → 77 | 273 | 0 | no: p95 |

On the N95 both backends now carry 50 busy agents in a two-minute step; before, SQLite
missed at 50 (p95 343 ms) and Postgres passed at 192 ms.

**15-minute soaks:** no timeouts or lost frames in any of them.

| Soak, 15 minutes | Calls/s | p95 ms | p95 per minute | Wake lag p95 ms | RSS | Open fds | Meets target |
|---|---|---:|---|---:|---|---|---|
| M4, SQLite, 150 agents | 103, steady | 21 (p99 48) | 14 in minute 0, rising slowly to 35 to 44 by the end | 44 | 69 → 145 MB, −6.2% once warm | 358 at most | yes |
| M4, SQLite, 250 agents | 166, steady | 400 (p99 1,450) | 14 in minute 0, 143 in minute 8, 1.8 s in minute 14 | 1,111 | 88 → 208 MB, +4.0% once warm | 746 at most | no: p95 drifts |
| M4, SQLite, 400 agents | 194, falling | 6,274 (p99 9,500) | 76 to 250 in minutes 0 to 2, 3.2 s by minute 5, 7.5 to 9.5 s from minute 8 | 4,425 | 119 → 235 MB | 1,468 at most | no: p95 drifts |
| M4, Postgres, 150 agents | 102, steady | 56 (p99 93) | 40 to 47 in minutes 0 to 8, then 60 to 81 | 124 | 62 → 95 MB (peak 112), −22% once warm | 350 at most | yes |
| N95, SQLite, 50 agents (two runs) | 27 and 26, falling | 4,011 and 5,035 | first run 66 to 83 in minutes 0 to 2, then 4 to 5.5 s; second run over 1.6 s from minute 2 | 3,960 and 5,555 | 49 → 100 MB | 218 at most | no: p95, 1 and 3 errors |
| N95, Postgres, 50 agents | 34, steady | 232 (p99 444) | 213 to 354 in every minute | 429 | 39 → 58 MB, +1.0% once warm | 160 at most | borderline: p95 just over |

Memory does not leak and file descriptors stay flat. Postgres holds flat on both machines.
On the M4 it now sustains 150 agents with a wide margin; on the N95 it sits just over the
target for the whole soak (the old build passed at 197 ms), so 50 is the edge there.
SQLite still slows as history accumulates: at 150 agents on the M4 per-minute p95 creeps
from 14 to 44 ms over the soak, still far under the target, while at 400 the pool fills from
minute 3, every store call waits on it (mean pool wait 35 ms), and p95 climbs to 9.5 s.
At 250 the drift is slower than before (p95 400 ms over the soak against 2,475 and
3,159 ms, crossing 200 ms per minute only in minute 9), but it still fails, so 150 stays the
sustained limit. On the N95, SQLite at 50 agents holds for the first few minutes at most,
then write transactions (`claim_task`, `insert_message`, `report_turn_at`,
`extend_session_leases`) take 150 to 250 ms each on average, calls queue on the writer until
SQLite's 5 s busy timeout, and a few fail with `database is locked`. The build from before
these changes fails that soak too, later but worse (p95 5.8 s, up to 14.6 s per minute). A
SQLite server that stays this busy for hours may drift further; that was not measured.

**Before and after** (the old numbers are the previous version of this section: `62bc4fb9`
with #234 on the M4, v0.1.13 on the N95):

| Run | Before | After |
|---|---|---|
| M4, SQLite, 250 agents | pass, p95 25 ms | pass, p95 15 ms |
| M4, SQLite, 400 agents | fail, p95 235 ms | pass, p95 90 ms |
| M4, SQLite, 600 agents | not run | fail, p95 2,955 ms |
| M4, SQLite, 15-minute soak | 150 passes, 250 fails | 150 passes (p95 21 ms, was 86), 250 fails (p95 400 ms, was 2,475 and 3,159) |
| M4, Postgres, 50 agents | pass, p95 54 ms | pass, p95 43 ms |
| M4, Postgres, 100 agents | passes 1 of 3 runs | pass, p95 40 ms |
| M4, Postgres, 150 agents | fail, p95 279 ms | pass, p95 44 ms; 15-minute soak passes at 56 ms |
| N95, SQLite, 50 agents | fail, p95 343 ms | pass, p95 72 ms; 15-minute soak fails |
| N95, Postgres, 50 agents | pass, p95 192 ms; soak 197 ms | pass, p95 89 ms; soak 232 ms (borderline) |
| N95, Postgres, 100 agents | fail, p95 2,237 ms, 1 error | fail, p95 305 ms, no errors |

The identity and session writes were the largest cost before: 4 to 5 write transactions per
MCP call, serialised on SQLite's single writer. With the settings cache, the throttled
touches and renewals, the token check as a read and read-first upserts they became mostly
reads. On the M4 that triples Postgres's limit (50 to 150) and moves SQLite's short-step
limit from 250 to 400. On the N95 the two-minute numbers improve on both backends, but the
15-minute SQLite soak still fails.

**What breaks first now.** A call still makes about 27 store calls, but the identity and
session work is now mostly reads. At SQLite 400 on the M4 the calls that route wakes
(`defer_wake`, `insert_wake_attempt`, `count_wake_attempts`) take 20% of store time,
`list_sessions` 11% and `insert_outbox` 5%; at Postgres 250 the wake routing takes 23% and
the identity reads (`get_agent`, `check_token`, `get_project`, `get_session`) about as much.
Past the SQLite knee every method slows together because the 10-connection pool is full,
and the first query of a request (`check_token`) absorbs the wait. On the N95 the identity
calls fall below 10% of store time on SQLite; the wake routing (26 to 29%), `insert_outbox`
(7 to 10%) and the write transactions above take the rest, and they slow down over the soak
(the disk there is shared with other services; whether that causes it was not isolated).
Outbox retention (#240)
keeps 30 days by default and sweeps hourly, so it cannot change a 15-minute soak; the
outbox, task-event and wake-log tables grow throughout every soak. Event delivery holds up
at every passing step (message event lag p95 under 50 ms), and memory and file descriptors
are not the limit (about 2.3 fds per agent).

On the **N95**, Postgres at 100 agents failed on latency (p95 305 ms) with no errors; the
task-lifecycle race seen before did not recur.

In real terms: agents call tools far less often than this harness, so a server carries more
real agents than these numbers.

**Sizing, as a rule of thumb from two machines** (not a model):

- **Postgres carried 150 busy agents on the M4 for 15 minutes**, and 50 on the 4-core
  mini-PC, where it sits right at the target. Plan on about 50 busy agents per Postgres
  server on small hardware and 150 on a fast desktop-class machine.
- **SQLite moves with the CPU and the disk**: on the M4, 400 busy agents for short bursts and
  150 sustained; on the N95, 50 for short bursts and not even 50 for 15
  minutes. On a fast multi-core machine it carries the most for short bursts; on a small,
  low-power box, or one whose disk other services share, choose Postgres.
- Two points do not show where between them a given machine falls, and a busy host moves
  them a lot. Run the harness on your own hardware before you plan near either number.

**Knobs:**

| Knob | Effect |
|---|---|
| `work.wake_on_new_task` (per project) | Off removes the new-task fan-out, the router's most expensive pass; agents then find new work with `fetch_inbox` or `task_claim` `next`. |
| `work.autonomy` (per project) | `off` skips autonomy's routing; pickup and chain add router work for idle agents. |
| `AXL_DB_POOL_SIZE` | The runtime pool's connections (default 10 on both backends). SQLite at 600 and the failing SQLite 400 soak held all 10; a larger pool was not measured. |
| `AXL_SQLITE_BUSY_TIMEOUT_SECS` | How long a SQLite connection waits for the writer (default 5 s). The N95 SQLite soaks hit it (`database is locked`), and so did the M4 SQLite 150 soak on the loaded machine; no quiet M4 run did. |
| `AXL_WAKE_LOG_RETENTION_DAYS` | Days of wake log kept (default 30, swept hourly). The wake caps read only an hour or a day back through an index, so the log's length no longer drives routing cost; a shorter retention keeps the table small. |
| `AXL_OUTBOX_RETENTION_DAYS` | Days of event outbox kept (default 30, swept hourly). A shorter retention keeps the table small on a busy server; it does not act within a single soak. |
| `AXL_RATE_LIMIT_PER_SEC`, `AXL_RATE_LIMIT_BURST` | Per token. The defaults (20/s, burst 100) cap one machine's agents together; raise them for a machine that runs many busy sessions. The harness lifts them, since one token stands in for every simulated machine. |
| Database placement | Postgres on the same host or a low-latency link: each routing pass runs its queries one after another, so round-trip time sets its throughput. |
| Open-file limit | About 2.3 descriptors per live agent; raise `ulimit -n` (or the container's `nofile`) above 4 × agents + 100 for headroom. |

SQLite runs in WAL mode with one writer; see [`DATABASE_URL`](#database_url) for the pool
and busy-timeout settings.

## Command-line reference

| Command | Purpose |
|---|---|
| `axl serve` | Run the server (needs `DATABASE_URL`). `--bind` and `--trusted-header` override the variables above. |
| `axl token create\|list\|revoke\|scopes\|grant\|ungrant` | Manage tokens and the scopes they are granted by hand (needs `DATABASE_URL`). |
| `axl install`, `login`, `logout`, `uninstall`, `status`, `service` | Set up a machine; see the [CLI reference](cli.md). |
| `axl bridge`, `axl hook` | Spawned by harnesses. |
| `axl migrate`, `axl project` | Migrate the database; manage projects. |
| `axl move` | Move all data to another server; reads `AXL_MOVE_FROM_SECRET` and `AXL_MOVE_TO_SECRET` (each server's `AXL_ADMIN_SECRET`) for unattended runs. See [moving to another server](cli.md#moving-to-another-server). |

Run `axl --help` for the full list.
