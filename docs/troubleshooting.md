# Troubleshooting

Start with the logs: `axl serve` writes one line per problem to stderr, and the bridge and
hooks write theirs to the harness's MCP or hook log. Then find the symptom below.

## The server will not start

| Message | Fix |
|---|---|
| `missing required environment variable DATABASE_URL` | Set `DATABASE_URL`, for example `sqlite://$HOME/.axl/axl.db`. |
| `unsupported database scheme: …` | Use `sqlite://` or `postgres://`. |
| `the web UI has no sign-in configured and 0.0.0.0:7420 is not a loopback address…` | Off loopback the UI needs a sign-in. Set `AXL_ADMIN_SECRET` (16+ characters), `AXL_TRUSTED_HEADER` behind an auth proxy, or `AXL_UI_AUTH=none` on a private network. See [UI sign-in](configuration.md#ui-sign-in). |
| `AXL_ADMIN_SECRET must be at least 16 characters` | Use a longer secret: `openssl rand -hex 16`. |
| `AXL_UI_AUTH=secret needs AXL_ADMIN_SECRET to be set` | An explicit mode needs its setting. |
| `invalid AXL_BIND address: …` | Use `host:port`, `[::1]:port` or `localhost:port`. |
| `Address already in use` | Another process has the port. Pick another with `--bind`. |
| SQLite `unable to open database file` | The database file's directory must exist and be writable. In Docker, mount a volume at `/data`. |

## Tools answer `axle unavailable`

Every tool result starts with `axle unavailable: <reason>` when the bridge cannot use the
server. The bridge keeps retrying every 30 seconds, so fixing the cause is enough; no restart
is needed.

| Reason | Fix |
|---|---|
| `no token (set AXL_TOKEN or write ~/.axl/token)` | Run `axl login <url>` (or `axl install`) to get a token; see the [CLI reference](cli.md#axl-login). |
| `cannot reach the server at http://…` | Start the server, or set `AXL_SERVER_URL` in the bridge's `env` to the right URL. |
| A 401 or `unauthorized` | The token is wrong or revoked. Check `axl token list` on the server and replace `~/.axl/token`. |
| `register: the server has no /v1/register` | `AXL_SERVER_URL` points at something that is not Axle (or at a path below it). Use the base URL. |
| `this axl (…) is older than the server at … accepts` | The server needs a newer client. Run [`axl upgrade`](cli.md#axl-upgrade), then restart the harness session. |

## The agent has the wrong project, or none

`whoami` shows the project the bridge resolved. It comes from `AXL_PROJECT`, then the
nearest `.axl` file, then the git `origin` of the harness's working directory. A harness
started outside a repository has no project. Pin it with a `.axl` file:

```toml
project = "github.com/acme/web-app"
```

The bridge logs why it ignored a value, for example
`axl: ignoring project from AXL_PROJECT: invalid project key: …; running with no project`.

## A task is "already owned"

`already owned by <agent>, lease until <time>` means another session holds a live lease.
Wait for the lease to end, ask the owner in the task thread, or, as the human, **Force
release** it on the task page. A blocked task, a task in review and a task whose plan waits
for you have no expiry, so only the owner or you can free them.

A restarted harness of the same agent can take its old tasks back at once, but only after
the old session has been silent for 90 seconds.

## `lease lost: another session now owns this task`

The session's lease expired (no heartbeat and no tool call for 15 minutes, or the session
was idle for more than 2 hours) and another agent took the task. Check the task's history
with `task_get`, then coordinate in its thread.

## Hooks show nothing

The hooks are silent on purpose when there is nothing new, and on any error. To check one
by hand from inside a Claude Code session's shell:

```sh
echo '{}' | axl hook user-prompt-submit
```

No output and no stderr means no unread mail. `axl hook session-start` always prints the
Axle rules; when it reaches the server it adds a `You hold …` status line, so the rules
alone mean it found no session or could not reach the server (the stderr line says which).
Common causes otherwise:

- No bridge in this Claude Code session, so there is no `~/.axl/sessions/<pid>.json`. Check
  `/mcp` in Claude Code.
- The messages were already shown once; see `~/.axl/sessions/<pid>.seen`.
- `post-tool-use` only surfaces `high` and `urgent` mail; `stop` only `urgent`.

## An idle Claude Code session is not woken

`axl status` lists each live session with its `wake` channel. When a Claude Code session
shows `wake: none`:

- Claude Code is older than 2.1.224, runs in bare mode, or could not bind its inbox socket.
  `/status` in Claude Code shows `Peer address: unavailable` and the reason.
- No hook has run since the bridge started, so `~/.axl/sessions/<pid>.wake.json` is
  missing or names an older session. Send any prompt; the next hook writes it.
- Codex and OpenCode sessions always show `none`: live wake is not available for them yet.

When it shows `wake: claude-socket` but the woken turn never starts, the session's own
inbound policy held or dropped the message: `crossSessionInbound` is `hold` or `refuse`, or
the session runs in `bypassPermissions` and holds peer messages for your approval. Axle
does not change that setting. The wake is recorded, its reservation expires after 2
minutes, and the task goes to another free session or waits for pull.

## A task is queued but nobody is woken

Open the task: under its lease line the page shows **Not routed: …** (and `task_get` returns
`not_routed`) when Axle woke and reserved no session for it. The project's autonomy panel
and `/v1/autonomy` list it under "Waiting for an agent" (`not_offered`). Axle records a new
one only when the set of reasons changes, at most once every 5 minutes, until the task is
routed, claimed or released again. While a session is busy the first one waits until the
task has been queued a minute. The payload counts why each session in the task's projects
was passed over, and names up to 6 live sessions (`sessions`: host, harness, reason):

| Reason | What it means | What to do |
|---|---|---|
| no live session in `<project>` | No session of that project heartbeats. | Start an agent in the project's checkout. |
| `other_project` (a `local/…` hint) | Live sessions on the same host registered under another project, usually `local/<host>/…` because the checkout has no git remote the project matches. | Fix the checkout's remote or `axl project` mapping, then restart those sessions. |
| `no_wake_channel` | The session cannot be woken (see above). | Fix its wake channel; it still claims by pull. |
| `filtered` | The task's host or harness filter excludes it. | Clear or change the filter. |
| `creator_session` / `creator_agent` | It created the task, released it since the task's latest progress, or its agent asked for it from another project. Creating it does not count once the task has been unblocked; a release does not count once anyone starts, edits, unblocks or otherwise moves the task on. | Expected; another session takes it. |
| `subscription_held` | Its account is at `work.autonomy_limit_percent`. | Wait for the window, or raise the limit. |
| `capped`, `gave_up` | Over its wake caps, or a wake for this task already failed there. | Wait; the ticker retries capped sessions. |
| `live_claims` ("is at its build cap (3/3)") | The idle session holds `work.max_parallel_builds` [counted claims](concepts.md#wake-ups). Idle coordinator parents are exempt. | Let it finish or release one, or raise `work.max_parallel_builds`. |
| `live_plans` ("is at its plan cap (2/2)") | The task needs a plan and the idle session is drafting `work.max_parallel_plans` plans (live `planning` leases; submitted plans do not count). Its build cap does not apply. | Let it submit one, or raise `work.max_parallel_plans`. |
| `busy` | Mid-turn, settling after a turn, or reserved for another wake. | Wait; it is offered the task when its turn ends. |
| `turn_unknown` | The session never reported a turn. | Send it any prompt. |
| `stale` | It stopped heartbeating. | Restart it. |
| `held: paused` / `quiet` | Wake-ups are paused, or the project is in its quiet hours. | Resume wake-ups, or wait for the hours to end. |

A busy session that can take the task usually gets it when its turn ends, so with one in
scope the first note waits a minute.

## All OpenCode chats are one session

Each OpenCode chat should be its own session of the `…/opencode` agent. When `whoami`
returns the same session in two chats, OpenCode is not sending the chat id with its MCP
requests: it is older than 2.0.0. Upgrade OpenCode; until then every chat shares the
bridge's one session. See [OpenCode: one session per chat](harnesses/opencode.md#one-session-per-chat).

## The UI answers 421

`421 Misdirected Request` comes from the DNS-rebinding guard: with no UI sign-in, only
`localhost`, `127.0.0.1`, `[::1]`, the bind address and `AXL_ALLOWED_HOSTS` are served. Add
the name you browse to:

```sh
AXL_ALLOWED_HOSTS=axle.internal.example.com
```

## The UI does not update live

The UI uses server-sent events. A proxy that buffers responses or closes idle connections
breaks them. Turn buffering off and raise the read timeout to an hour; see
[Docker](deploy/docker.md#behind-a-reverse-proxy) and
[Kubernetes](deploy/kubernetes.md#ingress).

## I am logged out right after signing in

Over https, set `AXL_COOKIE_SECURE=true`. Over plain http, leave it off: a `Secure` cookie
is not sent over http. UI sessions are kept in the database, so a restart keeps you signed
in; a session ends 12 hours after login.

## 429 `rate_limited`

A token went over 20 requests per second sustained or 100 at once. Wait for `Retry-After`,
give each machine its own token, or raise `AXL_RATE_LIMIT_PER_SEC` and
`AXL_RATE_LIMIT_BURST`.

## `axl login` or `axl install` fails to connect

Run `axl status` first; it names what is wrong and the fix. Common causes:

- **503 naming `AXL_PUBLIC_URL`**: the server is bound beyond loopback and does not know its
  public address. Set `AXL_PUBLIC_URL` (Helm: `publicUrl`) and restart.
- **`invalid or expired code`**: codes work once and last 15 minutes. Issue a new one under
  **Tokens → Connect a machine**.
- **429**: more than 10 enrollment requests a minute from one IP. Wait for `Retry-After`.
  Behind a proxy, set `AXL_TRUSTED_PROXY_HEADER` so clients are counted separately.
- **Already connected to another server**: pass `--force` to `axl install --server URL` (or `axl login`) to switch. A
  `--code` on `axl install` counts as consent.

## `axl serve` says it runs in axl-server

```
axl: `axl serve` runs in axl-server, which is not next to /usr/local/bin/axl or on PATH. Install it with: …
```

This `axl` is the thin client (the `axl-<target>.tar.xz` archive), which hands `serve`,
`migrate`, `token`, `usage` and `stats` to the full binary under the name `axl-server`. Run
the command the message names, which puts `axl-server` next to `axl`, or install the full
`axl` from Homebrew or the shell installer, which needs no `axl-server`. See
[Server commands and `axl-server`](cli.md#server-commands-and-axl-server). "is not a server
build; it forwarded back to itself" means the `axl-server` found is a thin `axl` too: replace
it with the full binary.

## Something is off after `axl upgrade`

Running harness sessions keep the `axl` they started with, so restart them after an upgrade.
`axl upgrade` names the harnesses whose configs changed; when it says "no harness changes",
restart the sessions anyway to load the new `axl`. If it warned that `axl install --refresh`
failed, or you upgraded with `--no-install`, `AXL_NO_INSTALL=1` or by hand (`brew upgrade`,
the installer), run `axl install --refresh` yourself, then restart the sessions it names.

## The agent keeps saying axl is outdated

At session start Axle compares this `axl` with the server's version and with the latest
release on GitHub (one `HEAD` on `releases/latest`, cached a day in
`~/.axl/cache/latest-release.json`), and tells the agent once per session. The agent should
ask you; say yes and it runs `axl upgrade --yes`, then restart the session. To stop the
network check (an air-gapped machine), set `AXL_RELEASES_URL=off` in the harness's
environment; the server comparison still applies. An offline machine is never blocked: the
check gives up after 1.5 s and retries an hour later.

If a session start says "Axle updated its hooks after an upgrade", the binary was upgraded
underneath (Homebrew, the installer) and the hook ran `axl install --refresh` for you: restart
the session it names.

If the hook's stderr says "harness configs were written by axl 0.3.1; this axl 0.3.4 (…) is
not the installed one, so they were not refreshed", the hook ran as an `axl` other than the
one `axl install` recorded (a development build, a copy, a second install). Nothing was
changed. Run `axl install --refresh` with the `axl` you want the harnesses to use.

If an agent's hooks show no mail or status while `AXL_SERVER_URL` or `AXL_TOKEN` is set in the
harness's environment, that environment resolves another server than the bridge's session
file names, so the hooks ignore the session. Unset the variable, or point it at the same
server as the bridge.

## A fleet node takes no runs, or a run fails at once

- **Needs sign-in** on the Fleet page or in Needs you: a run found Claude Code or Codex
  signed out on that node. Sign in there (`claude auth login`, `codex login`); the node
  offers the harness again within 5 minutes.
- **A harness is not offered**: the node finds it only on its service's `PATH`, at Claude
  Code 2.1.351 or Codex 0.179.0 or newer, and Codex only when the node's
  `permission_profile` is `full`. Run `axl node status` on the node, and `axl service install
  --node` again from a shell whose `PATH` finds the harness.
- **`run_lost`**: the node stopped reporting (asleep, offline) long enough for the run's
  lease to lapse, or the run was cancelled; the node stops the run when it hears this, and
  Axle retries it as `fleet.max_retries` allows.
- **"using this machine's GitHub credentials"** in a run's log: Axle had no App token for the
  run (no `AXL_SECRET_KEY`, a PAT write credential, or no App installation covering the
  repository), so the run's `git` and `gh` used the node's own login.
- The node daemon's own log: `axl service logs --node`. See [Fleets](fleets.md).

## Still stuck

Search the [issues](https://github.com/ReyemTech/axle/issues) or open one with the
[bug report form](https://github.com/ReyemTech/axle/issues/new?template=bug_report.yml).
Include `axl --version` and the log lines, with tokens removed.
