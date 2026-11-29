# Command-line reference

`axl` is one binary: the server, the bridge and hooks harnesses spawn, and the commands that
set up a machine. This page covers the setup commands and the server and token commands. For
`bridge` and `hook` see the [harness guides](harnesses/claude-code.md).

| Command | What it does |
|---|---|
| [`axl install`](#axl-install) | Connect this machine and configure every detected harness |
| [`axl login`](#axl-login) | Connect to a server, without touching any harness |
| [`axl logout`](#axl-logout) | Forget this machine's token |
| [`axl uninstall`](#axl-uninstall) | Undo `axl install` |
| [`axl status`](#axl-status) | Show what is connected and what is not |
| [`axl service`](#axl-service) | Run the server in the background on this machine |
| [`axl project`](#axl-project) | Pin this folder to a project, or show which one it uses |
| [`axl serve`](#server-and-tokens) | Run the server in the foreground |
| [`axl token`](#server-and-tokens) | Create, list and revoke tokens by hand |

## `axl install`

```sh
axl install [--server URL] [--code CODE] [--harness NAME]... [--local] [--port PORT] [--force] [--dry-run] [--yes]
```

Sets up this machine in one step: gets a token (logging in first when there is none), then
adds the bridge, hooks and a short instructions block to each harness it finds.

| Flag | Meaning |
|---|---|
| `--server URL` | Connect to this server, logging in first if the machine has no token for it. |
| `--code CODE` | A one-time code from the web UI (`XXXXX-XXXXX`), used with `--server`. Skips the browser. |
| `--harness NAME` | Only configure this harness: `claude-code`, `codex` or `opencode`. Repeat for several. |
| `--local` | Run the server on this machine as a [background service](#axl-service). |
| `--port PORT` | Port for the local service (implies `--local`; default 7420). |
| `--force` | With `--server`: switch even if this machine is connected to another server. A `--code` counts as consent already. |
| `--dry-run` | Print the planned changes as a diff and write nothing. |
| `--yes` | Ask nothing. With no configured server and no `--server`, use local mode. |

With no server configured and no `--server`, an interactive terminal is asked "Run Axle on
this machine, or connect to a server?". A non-interactive run starts the local service
unless you pass `--server`. If the machine is connected to a different server, `--server`
with a `--code` switches and says "Switching from X to Y"; without a code, an interactive
terminal is asked, and a script gets an error naming `axl install --server Y --force`.

What it changes, per harness:

| Harness | Bridge | Hooks | Where |
|---|---|---|---|
| Claude Code | yes | yes: SessionStart, UserPromptSubmit, PreToolUse (Agent/Task only), PostToolUse, Stop, Notification, SessionEnd, PreCompact, SubagentStart, SubagentStop | An Axle-owned plugin under `~/.axl/integrations/claude-code/`, linked into `~/.claude/skills/axle` (user-scope entries in `~/.claude.json` and `~/.claude/settings.json` as the fallback), and the rules block in `~/.claude/CLAUDE.md` |
| Codex | yes | yes: SessionStart, PostToolUse, Stop | `~/.codex/config.toml` |
| OpenCode | yes | none: OpenCode has no shell hooks | `~/.config/opencode/` |

Each harness also gets a short block of instructions telling the agent how to use the Axle
tools, between `# >>> axle >>>` and `# <<< axle <<<` markers: `~/.claude/CLAUDE.md` for
Claude Code (created if missing) and `AGENTS.md` for Codex and OpenCode. `axl uninstall`
removes exactly that block. Codex hooks run `axl hook <event> --harness codex`.
Codex asks you to trust new hooks the next time it starts; review them with `/hooks`.
Existing hand-made `axle` entries are adopted rather than duplicated. An install made
before the PreCompact hook gets it the next time you run `axl install`; until then a
compaction still resumes with the [resume block](harnesses/claude-code.md#resuming-after-compaction),
with the workspace last reported by a tool call.

Before it edits a file, `axl install` saves a copy as `<file>.axl-backup-<UTC timestamp>`
and records every change in `~/.axl/install-manifest.json`, which `axl uninstall` reads.
Running it again is safe: it changes only what differs. Use `--dry-run` to see the diff
first.

## `axl login`

```sh
axl login <url> [--code CODE] [--no-browser] [--force]
```

Connects this machine to a server and saves the token. Use it when you want the connection
without configuring harnesses; `axl install` calls it for you.

| Flag | Meaning |
|---|---|
| `<url>` | The server, for example `https://axle.example.com`. Default: `AXL_SERVER_URL`, then `~/.axl/config.toml`, then `http://127.0.0.1:7420`. |
| `--code CODE` | Redeem a one-time code from **Tokens → Connect a machine**. |
| `--no-browser` | Print the approval URL instead of opening a browser. |
| `--force` | Switch to a different server than the one this machine is already connected to. |

Without `--code`, login uses the device flow: the CLI prints a short code and opens the
server's approval page; you approve it in the web UI and the CLI picks the token up. See
[enrollment](security.md#enrollment) for how both paths work.

## `axl logout`

```sh
axl logout [--revoke]
```

Deletes `~/.axl/token`. With `--revoke` it also revokes that token on the server first, so
it stops working everywhere.

## `axl uninstall`

```sh
axl uninstall [--harness NAME]... [--service [--purge]] [--revoke]
```

Removes what `axl install` added to each harness, using the manifest it kept. Edits you made
to those files are left alone.

| Flag | Meaning |
|---|---|
| `--harness NAME` | Only undo this harness (repeatable). |
| `--service` | Also stop and remove the local background service. The database is kept. |
| `--purge` | With `--service`: also delete the local database. |
| `--revoke` | Revoke this machine's token on the server and forget it. |

## `axl status`

```sh
axl status
```

Prints one line each for the server, the token, the local service (when there is one) and
every harness, with a `fix:` line under anything that needs attention. It is the first
thing to run when an agent cannot reach Axle.

## `axl project`

```sh
axl project pin <key>
axl project pin --show
```

`pin` writes `project = "<key>"` to the `.axl` file of the git top level, or of the current
directory outside a repository, so every session in that tree uses `<key>` whatever its
remote. An existing `.axl` keeps its other lines and comments; only `project` changes. The
key must use letters, digits and `. _ : @ - /`, up to 200 bytes.

`--show` prints the key a session started here would use and where it comes from:
`AXL_PROJECT`, the `.axl` file (with its path), the git `origin` remote, or a local project
for a folder with no remote. See [projects and identity](concepts.md#projects-and-identity).
Neither form needs the server.

Three more lines cover token usage: `usage` (`on`, or `off (AXL_USAGE=off)` /
`off ([usage] enabled = false)`; `off (config.toml unreadable: …)` with a fix when the file
does not parse, since the collector then sends nothing), `usage billing` (the billing kind per
harness, `(from config)` when `[usage.billing]` set it, `(not a billing kind; ignored)` for
a value it does not know, or `not reported yet`) and
`usage report` (`last sent <time>` or `none sent yet`).

When the server is reachable, each live session on this machine (a bridge whose harness is
still running) gets a `session` line with what the server knows about it:

```text
session  claude-code · github.com/acme/web-app · wake: claude-socket · turn: idle
```

`wake` is how Axle can wake the session when it is idle (`none` means it cannot); `turn`
is `busy`, `idle` or `unknown`, as the hooks last reported it. Today only Claude Code
2.1.224 or later can be woken (`claude-socket`, through its inbox socket; see
[Claude Code: waking an idle session](harnesses/claude-code.md#waking-an-idle-session)).
Codex and OpenCode sessions show `none`. A new Claude Code session can show `none` until one of
its hooks has run after the bridge started, and shows it again once its socket stops
answering. A session whose bridge talks
to a different server is listed as `another server (<url>)` and not asked about, so your
token only ever goes to the configured server. These lines are information only and never
carry a fix.

## `axl service`

```sh
axl service install [--port PORT]
axl service uninstall | start | stop | restart | status | logs
```

Runs the server in the background on this machine: a launchd agent
(`com.reyemtech.axle`) on macOS, a systemd user unit (`axle.service`) on Linux. It starts at
login and listens on loopback, port 7420 unless `--port` says otherwise (the port is
remembered for later installs).

| Subcommand | Meaning |
|---|---|
| `install` | Install the service and start it. |
| `uninstall` | Stop and remove the service. The database is kept. |
| `start`, `stop`, `restart` | Control it. |
| `status` | Show whether it is running. |
| `logs` | Print the end of `~/.axl/logs/axl.log`. |

## Server and tokens

```sh
axl serve [--bind ADDR] [--trusted-header NAME]
axl token create --label NAME | list | revoke ID
axl usage reprice [--since DATE] [--unpriced]
```

`axl serve` runs the server in the foreground and needs `DATABASE_URL`; the flags override
`AXL_BIND` and `AXL_TRUSTED_HEADER` (see [configuration](configuration.md)). `axl token`
also needs `DATABASE_URL`. It is the manual and admin path: `create` prints a token once
(redirect it into `~/.axl/token` with mode 0600), `list` shows id, label, creation, last use
and revocation, and `revoke` cuts one off by id. For normal onboarding use `axl install` or
**Tokens → Connect a machine** instead. `axl migrate` has its own `--help`.

`axl usage reprice` recomputes the stored cost of token usage records with the current price
table: the built-in one plus `AXL_PRICES_FILE` if set (see
[configuration](configuration.md#prices)). It needs `DATABASE_URL`. `--since` limits it to
records at or after a date (`YYYY-MM-DD`, UTC midnight, or an RFC 3339 timestamp);
`--unpriced` only touches records that have no price yet, so prices already stored stay as
they were. It prints `axl: repriced N records (M without a price)` to stderr, where M counts
the records whose model the table still does not know. Run it after changing the price table
or the prices file; the server does not need to stop.

## Files on the client

| Path | Contents |
|---|---|
| `~/.axl/config.toml` | `server_url` and `port`, written by `login`, `install` and `service`. |
| `~/.axl/token` | This machine's token, mode 0600. |
| `~/.axl/install-manifest.json` | What `axl install` changed, for `axl uninstall`. |
| `~/.axl/sessions/<pid>.json` | The bridge's session, for the hooks to find. `<pid>.seen` lists messages the hooks already surfaced; `<pid>.<session>.nudged` marks the one-time "working without an axle task" reminder as given, and `<pid>.<session>.leases` caches "holds a task" for 5 minutes. The bridge removes them with the session file. |
| `<file>.axl-backup-<UTC timestamp>` | A copy of a harness file from before it was edited. |
| `~/.axl/logs/axl.log` | The local service's log. |

`AXL_SERVER_URL` and `AXL_TOKEN`, when set, win over the files.
