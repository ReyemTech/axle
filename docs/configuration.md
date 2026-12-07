# Configuration

Axle is configured with environment variables. The server reads them at start; the bridge
and hooks read theirs each time they start. `axl serve` flags override the matching
variables.

## Server (`axl serve`)

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | required | Database to use: `sqlite://…` or `postgres://…` (see [below](#database_url)). Also read by `axl migrate` and `axl token`. |
| `AXL_MIGRATE_DATABASE_URL` | unset | Postgres only: the schema owner's URL. When set, migrations run as this role, which then grants the `DATABASE_URL` role what serving needs; the server runs as that role. See [Postgres roles](#postgres-roles). |
| `AXL_DB_POOL_SIZE` | backend default | Maximum connections in the runtime database pool. A positive whole number; in-memory SQLite stays at one connection. |
| `AXL_SQLITE_BUSY_TIMEOUT_SECS` | `5` | Seconds each SQLite connection waits for a busy database before returning an error. A positive whole number. |
| `AXL_BIND` | `127.0.0.1:7420` | Listen address: a socket address such as `0.0.0.0:7420` or `[::1]:7420`, or `localhost:<port>`. `--bind` overrides it. |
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
| `AXL_WAKE_LOG_RETENTION_DAYS` | `30` | Days of wake log (every wake and headless attempt, which the wake caps count) the server keeps. Once an hour, and at start, it deletes older rows in batches. The session caps look back an hour and the daily caps a day, so any value keeps them exact. Two checks look further and then see only this far: a session that failed a wake for a task is not woken for it again, and autonomy counts its resume prompts since the task's last progress. `0` keeps the log forever. A whole number, 0 or more. |
| `AXL_PRICES_FILE` | unset | A TOML file of API prices merged over the built-in table (see [Prices](#prices)). A file that cannot be read or parsed stops the server at start. Blank means unset. |
| `AXL_GITHUB_TOKEN` | unset | A read-only, fine-grained GitHub token for the [GitHub delivery source](delivery.md#github). Unset or blank: the source is off, and projects with delivery stages show "GitHub token missing". It is never logged, returned or shown. A new token needs a restart. |
| `AXL_GITHUB_MERGE_TOKEN` | unset | A second fine-grained token, with Contents and Pull requests read and write, used for **Merge PR**, for posting `@codex review` requests and the review-cap note on PRs ([review rounds](delivery.md#review-rounds-and-findings)), and, when `delivery.retarget_stacked` is on, retargeting stacked child PRs after their parent merges ([stacked pull requests](delivery.md#stacked-pull-requests)). Needs `AXL_GITHUB_TOKEN` too. Unset or blank: no UI merges, no review requests (agents are asked to post them) and the poller gives a manual retarget command. Never logged, returned or shown. A new token needs a restart. |
| `AXL_GITHUB_POLL_SECS` | `90` | Seconds between GitHub poll cycles. At least `30`. |
| `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` | `100` | The most GitHub requests one cycle makes, `2` to `100` (one CI read is two requests, so a lower value would never read CI; startup refuses it). The poller also stays under a tenth of GitHub's last reported remaining budget; this only lowers the ceiling. |
| `AXL_GITHUB_API_URL` | `https://api.github.com` | The GitHub API base. Must be `https://`, except for a loopback host (a test stub). The token is sent only here. |
| `AXL_SECRET_KEY` | unset | 32 random bytes in standard base64 (`openssl rand -base64 32`). Seals each project's [delivery webhook](delivery.md#signed-webhook) secret at rest (XChaCha20-Poly1305). Unset or blank: webhooks are off (their URLs answer `404`) and the Delivery panel says so; `axl report` with an agent token still works. Anything else stops startup naming the variable. Keep it across restarts and upgrades: secrets sealed under another key no longer open, and their webhooks answer `404` until you create a new secret. In Helm: `secretKeySecret`. |
| `AXL_METRICS_BIND` | unset | Address of a second listener that serves only Prometheus metrics at `GET /metrics`, in the same forms as `AXL_BIND`, such as `0.0.0.0:9420`. It has **no sign-in**: keep it off the public ingress (see [Metrics](#metrics)). Unset or blank: no metrics listener. It must differ from `AXL_BIND`. |

Invalid values stop the server at start with a message naming the variable, for example
`AXL_RATE_LIMIT_BURST must be a positive whole number, got "0"`.

### Settings in the database

Preferences that the owner changes while the server runs live in the database, not in the
environment: the board's column cap and delivery layout (one Shipping column or a column
per stage), the default view, the theme, review and wake-up rules
and more. Change them on the web UI's [Settings page](web-ui.md#settings); they take effect on
the next request, with no restart, and agents read them with
[`settings_get`](mcp-tools.md#settings_get). The Done column's auto-ack is the
`done.auto_ack_days` setting; the deprecated `AXL_DONE_AUTO_ACK_DAYS` only changes its built-in
default.

**Quiet hours use the server's local time.** The `work.quiet_hours` ranges are read in the
time zone of the machine `axl serve` runs on, daylight saving included: set `TZ` (for example
`TZ=Europe/Berlin`) in the server's environment to choose it. With `TZ` unset a container
usually runs in UTC. The official image includes the zone database. A range includes its
start and excludes its end, and one whose end is earlier than its start runs past midnight
(`22:00`-`07:00`). A wake that was deferred because its session was busy (see
[wake-ups](concepts.md#wake-ups)) is held by quiet hours too and stays pending until they end.

**Autonomy** (`work.autonomy` and the `work.autonomy_*` keys, listed on the
[Settings page](web-ui.md#settings)) is off by default; see [autonomy](concepts.md#autonomy).
The daily API budgets count from midnight in the server's local time, like quiet hours.
`work.autonomy_limit_percent` (50 to 100, default 80) is the share of a subscription
account's 5-hour or weekly window at which autonomy will stop waking its sessions until that
window resets; a reading older than 15 minutes, or past its reset, counts as no reading (see
[harness limits](concepts.md#harness-limits-and-autonomys-gate)).

**Local review before pushing** (per project, all enforced): agents review their own diff
locally before each push of a pull request branch and fix what it finds, so the review rounds Axle
requests on GitHub become a final check. Local rounds do not count toward `review.max_rounds`.

| Key | Values | Default | What it does |
|---|---|---|---|
| `review.local` | on / off | on | "Review locally before pushing". Off: agents skip it. |
| `review.local_rounds` | 1 to 5 | 2 | Most rounds (a review run plus its fixes) before a push; agents stop early once a round finds nothing at `review.blocking_severity` or worse. |
| `review.local_reviewer` | `auto`, `codex`, `claude` | `auto` | Who reviews. `auto` uses the other vendor (Codex for a Claude agent, Claude for a Codex agent) when it is available, else the agent's own; for other harnesses, whichever has headroom, Codex first. |

Agents learn whether to review, and with whom, from `review_local` in
[`whoami`](mcp-tools.md#whoami). It is gated on subscription headroom at
`work.autonomy_limit_percent`, read from the limit readings of the reviewer's account on the
agent's machine. The other vendor counts as available only when that machine has a usable
reading for it under the limit; the agent's own vendor, or a reviewer named outright, fails
open: no usable reading allows it, and only a reading at the limit holds it.

**New tasks wake agents.** `work.wake_on_new_task` (per project, on by default) makes a new
open task that nobody is routed to wake every live session that may claim it, except its
creator's; busy sessions get it when their turn ends, and the first claim wins (see
[new tasks](concepts.md#new-tasks)). Turn it off for a project whose agents should only pull
work.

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
an agent created. The agent is told at once either way. Decisions (plans, work requests,
tasks blocked on you, no progress, replies, handoffs, the review cap, a review of a task you
created) always show at once, and a stalled agent shows after `work.stall_minutes` with no
extra wait. The time counts from when the problem started, so a card that shows reads how
long it has really waited; see [Needs you](web-ui.md#decisions-and-problems).

### Fixed in this release

These are not configurable yet:

| Setting | Value |
|---|---|
| Task lease | 15 minutes |
| Heartbeat renewal stops after no tool call for (every `axl hook` event counts as one) | 2 hours |
| A delegation reads as `quiet` after no activity for | 5 minutes (it shows in Needs you as stalled after the project's `work.stall_minutes`, a setting, unless its task is done or cancelled or its task's PR merged or closed) |
| A delegation's brief | 64 KB |
| Delegations listed per task in a resume block | 5 (open ones first) |
| A session is stale after no heartbeat for | 90 seconds |
| Bridge heartbeat interval | 30 seconds |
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
| Wake ticker (expire reservations, place queued work) | every 15 seconds |
| One wake delivered to a harness by the bridge (reported once, never retried) | 30 seconds |
| Bridge re-checks its wake channel (Claude Code inbox socket) | every heartbeat while not wakeable, and on each reconnect |

The bridge reads Claude Code's `CLAUDE_CODE_MESSAGING_SOCKET` and
`CLAUDE_CODE_MESSAGING_TOKEN` through the hooks, which copy them to
`~/.axl/sessions/<pid>.wake.json` (0600). There is nothing to configure, and Axle never
changes Claude Code's `crossSessionInbound` setting; see
[Claude Code: waking an idle session](harnesses/claude-code.md#waking-an-idle-session).

### Prices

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

The endpoint has no authentication, so only the scraper should reach it: a cluster-internal
Service port, a private network or a loopback bind with a local agent. Never route it through
the public ingress. See [Security: metrics](security.md#metrics).

Every name starts `axl_`; counters end `_total`. Label values come from fixed sets, so the
number of series stays small. The one exception is `axl_account_limit_used_percent`, whose
`host`, `harness` and `account` grow with the machines and harness logins you enrol.

The gauges that count stored state (tasks, the wake queue, sessions, handoffs,
delegations, rate limits, the owner's unread messages) are read from the database when
Prometheus scrapes, at most once every 15 seconds: a scrape within 15 s of the last read
answers from that read, so a fast scraper cannot load the database. If one of those reads
fails, the scrape still answers `200` with the last values it had, and
`axl_scrape_errors_total` goes up by one.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `axl_build_info` | gauge (info), always `1` | `version` | The running `axl` version. |
| `axl_wakes_total` | counter | `trigger`, `outcome` | Wake attempts logged: what caused each (`human_post`, `peer_post`, `queue`, `ci_failing`, `autonomy_resume`, `handoff_continue`, …) and how it turned out (`sent`, `delivered`, `claimed`, `expired`, `failed`, `held`, `refused`, `skipped`, `deferred`). A pair appears after its first attempt. |
| `axl_sse_subscribers` | gauge | `stream` (`ui`, `v1`) | Open event streams: web UI pages (`/ui/live`) and agent bridges (`/v1/events`). |
| `axl_tasks` | gauge | `status` (`requested`, `open`, `planning`, `claimed`, `blocked`, `review`, `delivering`, `done`, `cancelled`) | Tasks by status, every project. |
| `axl_wake_queue_depth` | gauge | | Tasks waiting for a wake to hand them to a session: sanctioned, open (or with an expired lease) and not already being offered. |
| `axl_pending_wakes` | gauge | | Wakes held back until their session can take them. |
| `axl_sessions_live` | gauge | | Sessions with a heartbeat within the presence window (90 s). |
| `axl_handoffs` | gauge | `state` (`requested`, `composing`, `saved`, `resetting`, `awaiting_clear`, `consumed`, `cancelled`, `expired`) | Session handoffs: every live one, plus finished ones (`consumed`, `cancelled`, `expired`) changed in the last 24 hours. |
| `axl_delegations_open` | gauge | `status` (`active`, `quiet`, `lost`) | Open subagent delegations: `quiet` is active with no activity for 5 minutes, `lost` was left open when its session compacted or resumed, or you released it. |
| `axl_account_limit_used_percent` | gauge | `host`, `harness`, `account`, `window_minutes` | The latest reported use of each harness login's rate-limit window, `0`–`100`. `account` is the stored hash of the harness's account id (or `default`), never the id itself. A window leaves the output when its reading is swept. |
| `axl_human_unread` | gauge | | Unread messages in your inbox. |
| `axl_scrape_errors_total` | counter | | Database reads for the gauges above that failed during a scrape. |
| `axl_autonomy_held_tasks` | gauge | `reason` (`off`, `wake_paused`, `quiet_hours`, `api_budget`, `api_budget_all`, `api_unpriced`, `host_busy`, `caps`, `wake_failed`, `plan_submitted`, `review_cap`, `ci_pending`, `subagent_working`, `daily_cap`, `owner_offline`, `limit`, `no_reading`, `unknown_billing`, `ambiguous_account`) | Tasks the last autonomy pass (every 30 s) did not move, by the hold that stopped each: a project gate (wake-ups paused, quiet hours) counts every `claimed` and `planning` task of the project; otherwise the first task or session gate that held it. Each pass replaces the previous values. A task waiting on its idle time, or whose session is mid-turn, is not held. |
| `axl_autonomy_actions_total` | counter | `action` (`nudged`, `blocked`, `routed`) | What autonomy passes did: resume nudges sent, tasks blocked on you after unanswered nudges, open tasks routed to a session. |
| `axl_handoff_transitions_total` | counter | `to` (the `axl_handoffs` states) | Session handoffs moved to a state, by that state. A new request (`requested`) is not a move. |
| `axl_github_requests_total` | counter | `result` (`sent`, `not_modified`) | Requests the GitHub poller sent: `not_modified` is a `304` (free against the rate limit), `sent` any other answer. |
| `axl_github_cycle_requests` | gauge | | Requests the poller's last cycle sent, `304`s included. |
| `axl_github_cycle_deferred` | gauge | | Planned reads the poller's last cycle had no budget for; they go first in the next. |
| `axl_github_rate_limit_remaining` | gauge | | GitHub's `x-ratelimit-remaining` on the poller's last response that carried it. Absent until the first one. |
| `axl_store_query_seconds` | histogram, buckets 0.5 ms, 1 ms, 2.5 ms, 10 ms, 50 ms, 250 ms, 1 s, 2.5 s | `method` (a `Store` method name, such as `claim_task` or `metrics_counts`) | How long each database operation took, failed ones included. A method appears after its first call. With about 190 methods × 8 buckets (plus `+Inf`, `_sum` and `_count`), this is the largest family: up to about 2,100 series once every method has run. |
| `axl_tick_seconds` | histogram, buckets 1 ms, 5 ms, 25 ms, 100 ms, 500 ms, 2.5 s, 10 s, 30 s | `loop` (`wake`, `autonomy`, `handoff`, `github_poller`) | How long each pass of a background loop took: the wake ticker (every 15 s), the autonomy pass (every 30 s; a pass skipped because one is still running is not timed), the handoff ticker (every 15 s) and a GitHub poller cycle. A loop appears after its first pass. |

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
# Slowest store methods (95th percentile over 5 minutes)
topk(5, histogram_quantile(0.95, sum by (method, le) (rate(axl_store_query_seconds_bucket[5m]))))
# Tasks autonomy is holding, by reason
sum by (reason) (axl_autonomy_held_tasks) > 0
# GitHub budget running low
axl_github_rate_limit_remaining < 500
```

## Bridge and hooks (`axl bridge`, `axl hook`)

| Variable | Default | Meaning |
|---|---|---|
| `AXL_TOKEN` | read from `~/.axl/token` (`~/.axl/tokens/<name>` for a named server) | The agent's bearer token. Prefer the file (mode 0600), so the token is not in the harness's environment or config. |
| `AXL_SERVER_URL` | the selected server's URL, else `http://127.0.0.1:7420` | The server's base URL. Used by the bridge; hooks use the URL the bridge recorded in its session file. |
| `AXL_PROJECT` | from `.axl` or git `origin` | Pin the session's project key. See [projects and identity](concepts.md#projects-and-identity). |
| `AXL_OPENCODE_BIN` | first `opencode` on `PATH` | The `opencode` binary the bridge runs to wake OpenCode chats. See [OpenCode: waking an idle session](harnesses/opencode.md#waking-an-idle-session). |
| `AXL_OPENCODE_SERVER` | unset | Passed as `opencode api --server <url>` when waking OpenCode chats. |
| `AXL_HOST` | `host` in `~/.axl/config.toml`, else the system host name | This machine's name, the host part of every agent label. Read by the bridge and every `axl` command. See [machine names](cli.md#machine-names). |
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
starting the server.

`AXL_DB_POOL_SIZE` applies to the server's runtime pool for either backend. When unset, Axle
keeps SQLx's default of 10 connections; in-memory SQLite always uses one connection so every
operation sees the same database. The Postgres migration pool remains separate. SQLite's
`AXL_SQLITE_BUSY_TIMEOUT_SECS` is applied to each connection and defaults to five seconds.

Every row belongs to a **scope**. A database starts with one, `default` (its id is a random
UUIDv7 the first migration writes); `axl` serves that one. SQLite holds only it; Postgres
can hold several (each isolated by row-level security, see [Postgres roles](#postgres-roles)),
for programs that embed the store. Tokens
are server-wide and are granted scopes (`axl token scopes|grant|ungrant`, see the
[CLI reference](cli.md#server-and-tokens)). On Postgres the store sets the scope for each
transaction (`axl.scope_id`), and an insert made outside the store without it fails with
`axl.scope_id is not set`. Any other scheme is refused: `unsupported database scheme: mysql`.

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
[Load and soak test](../CONTRIBUTING.md#load-and-soak-test)). Each simulated agent is a
session that heartbeats like a bridge, holds an MCP session and an event stream, and makes a
tool call every 1 to 3 seconds (`whoami`, `fetch_inbox`, `ack_messages`, `send_message`, and
`task_create` → `task_claim` → `task_renew` → `task_complete`), which is several times busier
than a real coding agent. Ten agents share a project; every 30 seconds one agent creates 5
open tasks, so the new-task fan-out wakes its project; `work.autonomy` is `pickup`.

**Target:** p95 under 200 ms over every call, no errors or timeouts, new-task wake lag p95
under 2 s (task created → `WakeRequested` frame on the agent's stream), and RSS growing under
5% once warm.

**Machine:** Apple M4, 10 cores, 24 GB RAM, macOS 27.2. The server, the load generator
(4 worker threads) and Postgres 16.15 (in a Docker VM, OrbStack) share it. Release build,
default settings, 120 s per step on a fresh server and database.

| Backend | Agents | Calls/s | p50 ms | p95 ms | p99 ms | Errors + timeouts | Wake lag p95 ms | Event lag p95 ms | RSS at end MB | Open fds | Meets target |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| SQLite | 10 | 7 | 5.5 | 18 | 33 | 0 | 30 | 9 | 53 | 64 | yes |
| SQLite | 50 | 34 | 4.3 | 19 | 31 | 0 | 25 | 8 | 78 | 146 | yes |
| SQLite | 100 | 68 | 5.6 | 22 | 34 | 0 | 25 | 9 | 118 | 245 | yes |
| SQLite | **150** † | 102 | 7.3 | 43 | 78 | 0 | 57 | 14 | 143 | 351 | **yes** |
| SQLite | 200 | 134 | 11 | 343 | 749 | 0 | 753 | 32 | 171 | 548 | no: p95 |
| SQLite | 250 | 149 | 17 | 1,980 | 2,519 | 0 | 2,056 | 53 | 199 | 807 | no |
| SQLite | 500 | 134 | 56 | 19,450 | 20,686 | 0 | 19,727 | 460 | 234 | 2,008 | no |
| Postgres | 10 | 7 | 22 | 68 | 107 | 0 | 52 | 41 | 35 | 52 | yes |
| Postgres | **50** † | 34 | 17 | 80 | 144 | 0 | 167 | 27 | 49 | 155 | **yes** |
| Postgres | 75 | 50 | 29 | 628 | 1,314 | 0 | 782 | 59 | 60 | 228 | no: p95 |
| Postgres | 100 | 50 | 66 | 6,153 | 14,421 | 0 | 11,054 | 494 | 67 | 392 | no |
| Postgres | 250 | 53 | 400 | 30,001 | 30,002 | 384 timeouts | 29,206 | 1,208 | 131 | 1,078 | no |
| Postgres | 500 | 49 | 2,827 | 30,002 | 30,003 | 6,889 timeouts | 24,355 | 496 | 176 | 2,093 | no |

† Re-measured after the harness was changed to let in-flight calls finish before it counts
(the drain took under 0.1 s, with nothing left in flight). The first run of these rows read
p95 69 ms and p99 595 ms (SQLite 150), and p95 126 ms and p99 449 ms (Postgres 50): the
difference is run-to-run variance near the knee, and both still meet the target.

These runs did not yet count `Lagged` frames (an event stream that overflowed the server's
buffer of 1,024 events), so lost frames, if any, are missing from their lag numbers. The
knee rows, which passed, and the 5-minute soak were measured with event lag p95 under
30 ms, far from any backlog; the rows past the knee already fail on call latency alone. So
the conclusions stand, but the lag columns past the knee may understate the worst case. The
harness now fails a step that loses frames.

No step logged a SQLite busy or locked error, an internal error or a pool timeout, and
Postgres never went above the pool's 10 connections.

**Over time it slows down.** The table shows fresh servers. Under the same constant traffic,
latency climbs as history accumulates:

| Soak (SQLite) | Calls/s | p95 ms | Errors + timeouts | Wake lag p95 ms | RSS | Open fds |
|---|---|---|---:|---:|---|---|
| 100 agents, 5 minutes † | 68, steady | 21 in minute 1, 47 in minute 5 | 0 | 48 | 56 → 113 MB | 255 at most |
| 100 agents, 15 minutes | 68, steady | 22 in minute 1, 238 in minute 11, 810 in minute 15 | 0 | 569 | 57 → 111 MB, +2.8% once warm | 277 at most |
| 150 agents, 1 hour | 101 at first, 42 over the hour | 30,002 (calls time out at 30 s) | 9,920 timeouts | 11,952 | 66 → 116 MB (peak 142), −8.8% once warm | 590 at most |

Memory does not leak (RSS levels off after the first minutes) and file descriptors stay
flat. The time it takes to route a wake grows with the wake log: the per-session cap checks
count rows in `wake_attempts` with a query SQLite answers by scanning the whole table, under
the router's lock. So no agent count meets the target for an hour yet; the counts above are
what a server meets while its wake history is short.

**What breaks first: the wake router.** Every wake decision (a new task's fan-out, a direct
message's wake, a heartbeat or turn report that places queued work, a wake result) takes one
server-wide lock in `src/service/wake/`, and a new task's fan-out reads every session under it.
Past the knee, `task_create`, `send_message`, `/v1/heartbeat`, `/v1/turn` and
`/v1/wake/result` queue behind that lock (p50 of 1 to 25 s), while calls that never route
(`whoami`, `fetch_inbox`, `task_claim`, `task_renew`, `task_complete`) stay under about
250 ms. Throughput stops at about 150 calls per second on SQLite and 50 on Postgres, where
each of the router's queries is a network round trip. Event delivery itself holds up: a
message's `MessageCreated` frame reaches its recipient within 60 ms at the knee. Memory and
file descriptors are not the limit (about 4 fds per agent: the MCP session, its stream and
the event stream).

In real terms: agents call tools far less often than this harness, so a server carries more
real agents than the table's numbers. But the router's cost grows with the number of live
sessions and with the wake history, not only with traffic. On hardware like this, treat
**100 busy agents on SQLite** and **50 on Postgres** as the ceiling until the router's
queries stop growing with history, and expect a long-running, busy server to slow down
before it reaches them.

**Knobs:**

| Knob | Effect |
|---|---|
| `work.wake_on_new_task` (per project) | Off removes the new-task fan-out, the router's most expensive pass; agents then find new work with `fetch_inbox` or `task_claim` `next`. |
| `work.autonomy` (per project) | `off` skips autonomy's routing; pickup and chain add router work for idle agents. |
| `AXL_RATE_LIMIT_PER_SEC`, `AXL_RATE_LIMIT_BURST` | Per token. The defaults (20/s, burst 100) cap one machine's agents together; raise them for a machine that runs many busy sessions. The harness lifts them, since one token stands in for every simulated machine. |
| Database placement | Postgres on the same host or a low-latency link: the router's queries run one after another, so round-trip time sets its throughput. |
| Open-file limit | About 4 descriptors per live agent; raise `ulimit -n` (or the container's `nofile`) above 4 × agents + 100. |

The connection pools are not configurable: SQLite runs in WAL mode with one writer and a
5-second busy timeout, and both backends use a pool of at most 10 connections.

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
