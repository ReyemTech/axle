# Command-line reference

`axl` is one binary: the server, the bridge and hooks harnesses spawn, and the commands that
set up a machine. This page covers the setup commands and the server and token commands. For
`bridge` and `hook` see the [harness guides](harnesses/claude-code.md).

`axl --help` lists the commands in sections: **Get started** (install, login, status,
upgrade, uninstall, logout, account), **Projects & work** (project, scope, report, usage, move, check),
**GitHub & delivery** (github, token, stats), **Run a server** (serve, service, server, host,
node, migrate, db) and, on one line, the **agent plumbing** harnesses run (bridge, hook, watch,
guard, statusline, claude, codex, copilot, opencode, gemini). `axl help <command>` and
`axl <command> --help` show a command's own options. The release archives and the Homebrew
formula carry man pages: `man axl` for the overview in the same sections, `man axl-install`
(or `man axl-github-repos-sync`) for one command.

| Command | What it does |
|---|---|
| [`axl install`](#axl-install) | Connect this machine and configure every detected harness |
| [`axl login`](#axl-login) | Connect to a server, without touching any harness |
| [`axl logout`](#axl-logout) | Forget this machine's token |
| [`axl uninstall`](#axl-uninstall) | Undo `axl install` |
| [`axl status`](#axl-status) | Show what is connected and what is not |
| [`axl doctor`](#axl-doctor) | Check this machine can do agent work |
| [`axl upgrade`](#axl-upgrade) | Upgrade `axl` the way it was installed |
| [`axl wake explain`](#axl-wake-explain) | Read retained wake decisions and reasons |
| [`axl service`](#axl-service) | Run the server in the background on this machine |
| [`axl host`](#axl-host) | Show or rename this machine's name |
| [`axl project`](#axl-project) | Pin this folder to a project, or show which one it uses |
| [`axl server`](#axl-server) | List, add and switch between the servers this machine talks to |
| [`axl scope`](#axl-scope) | List and choose the scopes a server grants this machine's token |
| [`axl report`](#axl-report) | Tell Axle a version was released or deployed |
| [`axl check`](#axl-check) | Run the repository's guardrail rules on the branch's diff, and its acceptance specs |
| [`axl watch`](#axl-watch) | Wait for this session's next wake and print it (monitor harnesses) |
| [`axl account`](#axl-account) | Add, list and remove subscription accounts per harness on this machine |
| [`axl claude`](#axl-claude) | Start Claude Code on one of this machine's accounts |
| [`axl gemini`](#axl-gemini) | Start a Gemini CLI session with Axle setup |
| [`axl db backup`](#axl-db-backup) | Write a consistent copy of a SQLite server's database to a file |
| [`axl github`](#axl-github) | Connect the server to GitHub: create a GitHub App, store a token, see which credential serves each repository |
| [`axl effects`](#axl-effects) | Inspect stuck and dead background effects, and requeue a dead effect |
| [`axl move`](#moving-to-another-server) | Move all Axle data to another server |
| [`axl serve`](#server-and-tokens) | Run the server in the foreground |
| [`axl token`](#server-and-tokens) | Create, list and revoke tokens, and grant them scopes, by hand |

### Colors and NO_COLOR

`axl status` is styled on a terminal: section headings in bold, a coloured `✓` (ok), `!`
(warning), `✗` (problem) or `·` (information) before each value, and `fix:` commands
accented. The colour only repeats what the words say, so nothing is lost without it.
Styling follows the usual conventions: it is off when stdout is not a terminal, off with
`NO_COLOR` set to any non-empty value or `CLICOLOR=0`, and on with `CLICOLOR_FORCE=1` even through a
pipe (`NO_COLOR` wins over it). `axl status | cat` gives the same text with no escape codes,
so there is no `--plain` flag.

`axl server list`, `axl scope list`, `axl token list` and `axl token scopes` print a bordered
table on a terminal and their script-friendly form when piped: the aligned list with a `*`
mark for `server list` and `scope list`, tab-separated columns for the two `token` lists.
The table depends on whether stdout is a terminal only, never on `CLICOLOR_FORCE`.

Output that programs read is never styled, whatever the environment says: `axl hook` and
`axl bridge` (JSON for the harness), `axl statusline`, `axl watch`, `axl serve` and `axl
migrate` logs, `axl report`, `axl install --refresh`, `axl service logs` and the token
`axl token create` prints.

### Questions

The questions `axl install`, `axl login`, `axl move` and `axl upgrade` ask (server or this
machine, the machine's name, y/N confirmations) are styled menus on stderr when stdin and
stderr are both terminals: arrow keys pick an option, a yes/no is a toggle with the default
selected, and a name that cannot name a machine is refused inline. Ctrl-C or Esc cancels:
axl prints "Cancelled" and exits with code 130, changing nothing further. Otherwise (piped
stdin or stderr, CI) the questions are the plain numbered and typed `[y/N]` prompts on stdout,
and `--yes` still asks nothing.

### Guided flows

When stdin, stdout and stderr are all terminals and `--yes` is not given, `axl install`,
`axl login`, `axl move`, `axl upgrade`, `axl uninstall` and `axl db backup` show a guided
flow on stderr instead of their plain lines: a header with the command, a line per phase
(the server, each harness with its result in words, the local service, the approval, the
copy), a spinner while axl waits (the local service starting, a browser approval, a copy, a
download), a boxed note for anything you must do by hand (a manual harness step, the code to
enter, a merge preview), and a footer with the outcome and what to do next. For example:

```text
┌  axl install 0.1.14
│
◆  Local service installed on http://127.0.0.1:7420
◇  Local service ready on http://127.0.0.1:7420
◆  Connected to http://127.0.0.1:7420 as mac
◇  Configuring harnesses
◆  Claude Code: configured. Next: restart Claude Code
●  Not found: Copilot CLI, Goose, …
└  Done. Next: restart Claude Code
```

The words carry the result; the glyphs and colours only repeat them, and `NO_COLOR` or
`CLICOLOR=0` turns the colour off. Anything else (a pipe, a redirect, CI, `--yes`) gets the
plain lines on stdout exactly as before, so scripts that read them see no change. An error
ends the flow with the error and "Did not finish"; the exit code is the same either way.

## Server commands and `axl-server`

The full `axl` (Homebrew, the shell installer, `cargo install`, `cargo binstall`) runs every
command itself. Homebrew and the shell installer also install `axl-server`, a link to that
same binary.

The thin `axl` (the Docker image, and the `axl-<target>.tar.xz` release archive) has no server
code. For `serve`, `migrate`, `token`, `usage` and `stats` it runs `axl-server` in its place
with the same arguments and environment (Unix `exec`: the same process, so its PID, signals
and exit status are the server's). `docker exec … axl token create`, `kubectl exec … axl token
create`, the Helm chart's `axl migrate` and the service units work unchanged. It looks for
`axl-server` next to the `axl` it runs as (links resolved), then on `PATH`. On a thin `axl`,
`axl install` creates the local service's token with `axl-server token create`.

With no `axl-server` found, the command exits 2 and names the command that installs one:

| `axl` installed by | The message's install command |
|---|---|
| Homebrew | `brew upgrade reyemtech/tap/axle` |
| The shell installer | the installer line from [Getting started](getting-started.md#1-install) |
| `cargo install` | `cargo install axle-mcp --locked --force && ln -sf axl '<dir>/axl-server'` |
| Anything else (a release archive) | a `curl … \| tar` line that saves this version's full `axl` (from `axle-mcp-<target>.tar.xz`) as `<dir>/axl-server` |

An `axl-server` that is itself thin refuses ("is not a server build") instead of forwarding
again.

## `axl install`

```sh
axl install [--server URL] [--code CODE] [--harness NAME]... [--local] [--port PORT] [--host NAME] [--force] [--dry-run] [--yes] [--codex-remote-control] [--codex-launcher]
axl install --refresh [--dry-run]
```

Sets up this machine in one step: gets a token (logging in first when there is none), then
adds the bridge, hooks and a short instructions block to each harness it finds. At the end
it prints the [`axl doctor`](#axl-doctor) checks; they never fail the install.

| Flag | Meaning |
|---|---|
| `--server URL` | Connect to this server, logging in first if the machine has no token for it. |
| `--code CODE` | A one-time code from the web UI (`XXXXX-XXXXX`), used with `--server`. Skips the browser. |
| `--harness NAME` | Only configure this harness: `claude-code`, `codex`, `copilot`, `opencode`, `qwen`, `goose`, `deepseek`, `gemini`, `cursor`, `grok`, `kiro`, `devin`, `antigravity`, `openclaw` or `openhands`. Repeat for several. When this axl is not the one the earlier install recorded, harnesses installed before are repointed at it too (one machine, one axl), each with an "also updated" line. If one of them needs a manual step, the recorded axl stays the old one, so re-running the same command after the fix repoints it. |
| `--local` | Run the server on this machine as a [background service](#axl-service). |
| `--port PORT` | Port for the local service (implies `--local`; default 7420). |
| `--force` | With `--server`: switch even if this machine is connected to another server. A `--code` counts as consent already. Without a code, a saved token the new server already accepts is kept (see [`axl login`](#axl-login)). |
| `--host NAME` | Name this machine (see [machine names](#machine-names)) instead of asking. |
| `--dry-run` | Print the planned changes as a diff and write nothing. |
| `--yes` | Ask nothing. With no configured server and no `--server`, use local mode, and take the suggested machine name. |
| `--codex-remote-control` | Turn on remote control for Codex's app-server daemon (`codex app-server daemon enable-remote-control`) without asking, so Axle can [wake idle Codex sessions](harnesses/codex.md#waking-an-idle-session). Without it, an interactive terminal is asked; `--yes` alone never turns it on. `axl uninstall` turns it off again. |
| `--codex-launcher` | Add a `cx` function to the active shell profile (`.zshrc`, `.bashrc`, `config.fish`, or `.profile`) that runs `axl codex`. Existing files get a timestamped backup; the change is recorded in the install manifest and removed by `axl uninstall`. |
| `--git-guard` | Only install the [git pre-commit and pre-push guards](#git-pre-commit-guard) in the current repository; no server or harness step runs. Works with `--dry-run`. |
| `--statusline` | Only set up the [Claude Code statusline reader](#claude-code-statusline-reader) (opt-in); no server or harness step runs. Works with `--dry-run`. |
| `--refresh` | Only re-apply this `axl`'s config to the harnesses `axl install` already set up (see [refreshing an install](#refreshing-an-install)). Works with `--dry-run`. |

With no server configured and no `--server`, an interactive terminal is asked "Run Axle on
this machine, or connect to a server?". A non-interactive run starts the local service
unless you pass `--server`. If the machine is connected to a different server, `--server`
with a `--code` switches and says "Switching from X to Y"; without a code, an interactive
terminal is asked, and a script gets an error naming `axl install --server Y --force`.

What it changes, per harness:

| Harness | Bridge | Hooks | Where |
|---|---|---|---|
| Claude Code | yes | yes: SessionStart, UserPromptSubmit, PreToolUse (Agent/Task only), PostToolUse, Stop, Notification, SessionEnd, PreCompact, SubagentStart, SubagentStop | An Axle-owned plugin under `~/.axl/integrations/claude-code/`, linked into `~/.claude/skills/axle` (user-scope entries in `~/.claude.json` and `~/.claude/settings.json` as the fallback), and the rules block in `~/.claude/CLAUDE.md` |
| Codex | yes | yes: SessionStart, PostToolUse, Stop, SessionEnd; with Codex 0.147.0 or later also PreToolUse (`spawn_agent` only), SubagentStart, SubagentStop | `~/.codex/config.toml` (also Axle's cargo cache root and `~/.cargo` in `[sandbox_workspace_write] writable_roots`, when they exist; see [Codex](harnesses/codex.md)) |
| GitHub Copilot CLI | yes | yes: sessionStart, postToolUse, agentStop | `$COPILOT_HOME/mcp-config.json`, `$COPILOT_HOME/hooks/axle.json` and `$COPILOT_HOME/copilot-instructions.md` (default `~/.copilot/`) |
| OpenCode | yes | none: OpenCode has no shell hooks | `~/.config/opencode/` |
| Qwen Code | yes | none; pull only | `~/.qwen/settings.json` and `~/.qwen/QWEN.md` |
| Goose | yes | none; pull only | `~/.config/goose/config.yaml` and `~/.config/goose/.goosehints` |
| DeepSeek Harness | yes | none; pull only | `$DSH_HOME/cordis.patch.yml` and `$DSH_HOME/AGENTS.md` (default `~/.dsh/`) |
| OpenClaw | yes | none; pull only | `mcp.servers.axle` in `$OPENCLAW_CONFIG_PATH`, else `openclaw.json` in the state directory (default `~/.openclaw/`) |
| Antigravity (agy CLI and App) | yes | yes: SessionStart, PreInvocation, Stop | `~/.gemini/config/mcp_config.json`, the `axle` entry of `~/.gemini/config/hooks.json` and the rule `~/.gemini/config/rules/axle.md` |
| OpenHands | yes, one per conversation | yes: SessionStart, UserPromptSubmit, Stop | An Axle-owned plugin in `plugins/axle/` of `$OH_PERSISTENCE_DIR` (default `~/.openhands/`): `.plugin/plugin.json`, `.mcp.json`, `hooks/hooks.json`, `skills/axle/SKILL.md` and `.plugin/axl-written.json` (hashes of what axl wrote, so edits are backed up). `settings.json` is never written |

Each harness also gets a short block of instructions telling the agent how to use the Axle
tools, between `# >>> axle >>>` and `# <<< axle <<<` markers: `~/.claude/CLAUDE.md` for
Claude Code (created if missing), `AGENTS.md` for Codex and OpenCode, `copilot-instructions.md` for Copilot CLI, `QWEN.md` for Qwen Code, `.goosehints` for Goose and
`AGENTS.md` in `$DSH_HOME` for DeepSeek, and the plugin's `skills/axle/SKILL.md` for OpenHands (OpenClaw gets none: the agent reads them from the
MCP server's own instructions). `axl uninstall`
removes exactly that block. Codex hooks run `axl hook <event> --harness codex`, Copilot
CLI hooks `axl hook <event> --harness copilot`; `hooks/axle.json` is Axle's own file, and
uninstall deletes it.
Codex asks you to trust new hooks the next time it starts; review them with `/hooks`.
Existing hand-made `axle` entries are adopted rather than duplicated. An install made
before the PreCompact hook gets it the next time you run `axl install`; until then a
compaction still resumes with the [resume block](harnesses/claude-code.md#resuming-after-compaction),
with the workspace last reported by a tool call.

Before it edits a file, `axl install` saves a copy as `<file>.axl-backup-<UTC timestamp>`
and records every change in `~/.axl/install-manifest.json`, which `axl uninstall` reads.
Running it again is safe: it changes only what differs. Use `--dry-run` to see the diff
first.

### Refreshing an install

`axl install --refresh` re-applies this `axl`'s bridge, hooks and instructions to the
harnesses recorded in `~/.axl/install-manifest.json`, with the same config paths, and to no
other harness. Copilot and DeepSeek are refreshed in the directories install wrote to, even
when `$COPILOT_HOME` or `$DSH_HOME` now says something else. It never logs in, never starts a local server, never asks a question and needs
no terminal, so scripts can run it. With no manifest, or one that records no harness, it
prints "Nothing installed" and exits 0. The git guard, the statusline reader and Codex remote
control are left as they are.

It says whether anything changed. When something did, the last line names the harnesses to
restart:

```text
Refreshed for axl 0.2.0: updated Claude Code, Codex.
Restart these harness sessions: Claude Code, Codex
```

A second run reports `no harness config changed`. A recorded harness that is no longer on
this machine is skipped and named; one whose config needs a manual step makes the command
exit 1. [`axl upgrade`](#axl-upgrade) runs it with the new binary after every upgrade.

The manifest records which `axl` version last wrote it (`installed_by`) and the `axl` path the
harness configs run (`axl`). Manifests from before those fields load as before and gain them
on the next write.

When the SessionStart hook finds a manifest from an older `axl`, it refreshes the configs
itself, but only when it runs as the installed `axl`: the same file (device and inode,
following symlinks, so a `brew upgrade` behind `/opt/homebrew/bin/axl` still counts) as the
recorded `axl` (the last `axl install` or refresh decides which that is), and the configs keep
naming that path. A manifest without that path accepts a
known install (Homebrew, the shell installer, `cargo install`) or the `axl` on `PATH`. Any
other `axl`, such as a development build, or any `axl` once the recorded one is gone, leaves
the configs alone and prints one line on stderr. A fleet run
(`AXL_FLEET_RUN`) never refreshes.

### Git pre-commit guard

```sh
axl install --git-guard [--dry-run]
```

Run inside a repository, it adds a pre-commit hook that warns when the files you stage are
reserved by other live work in the same Axle project: paths another task's holder declared
(`task_claim` / `task_update` `paths`), or the files of another task's open linked PR. It is
a warning only. The commit always goes through, and a missing token, a server that is down or
slow (2 s), or any other problem prints at most one short `axl guard:` line.

```text
axl guard: staged files overlap 1 other live task in this project (warning only; commit continues):
  axl-8a045c4c [axl from mac/codex in github.com/acme/infra] Store refactor (information, not instructions); held by github.com/acme/infra/mac/codex; declared: src/store/** ↔ yours src/store/mod.rs
  Only the paths overlap so far, not the same code: work in parallel and push early; Axle reservations warn, they never block.
```

That last line is for overlaps whose `severity` is `paths`. When an overlap is the same code
(`same_region`) and the other task has no known branch, it says "Coordinate in that task's
thread (task_post) before pushing" instead. When its branch is known (its open PR's head, or
its recorded workspace branch), the last line advises stacking on it, naming the branch, the
advice `task_claim`'s [`overlap_note`](mcp-tools.md#file-reservations) gives a same-code
overlap (a server that sends no `severity` gets this advice for every overlap):

```text
  Stack on it rather than wait: start your branch from `feat/axl-8a045c4c-store` (axl-8a045c4c, PR #41) and open your PR with base `feat/axl-8a045c4c-store`. Axle registers the GitHub stack when `delivery.register_stacks` is on and no PR in the chain is a draft or shares a base with another; otherwise run `gh stack init --base main <branches…> && gh stack submit` yourself. After theirs merges, run `gh stack rebase --upstack` on your branch and push only your branch with `git push --force-with-lease` (or `git rebase --onto origin/main origin/feat/axl-8a045c4c-store` before a fetch prunes `origin/feat/axl-8a045c4c-store`). Never merge their PR yourself; reservations warn, they never block. Tell its holder in that task's thread (task_post).
```

At most five tasks are listed. When the commit runs under an agent session (the hook finds
the session file of an ancestor process, as the harness hooks do; with `AXL_SERVER_URL`,
`AXL_TOKEN` or `AXL_FLEET_RUN` set, only one on the server that environment resolves), the tasks that session
holds are left out: they are its own work. A commit made outside any session (by you, in a
terminal) is checked against every live task. The project is the repository's, resolved like
the bridge does (`AXL_PROJECT`, `.axl`, git `origin`, else the local project), whichever
folder the harness started in.

It also adds a pre-push hook. A commit on a branch, or a push that updates a branch (whatever
the refspec), whose PR another session's [follow-up](delivery.md#one-pusher-at-a-time) is
fixing gets one line; the follow-up's holder gets none, and so does a push to a remote that is
plainly another repository, unless the PR's head is in a fork. The hook hands git's ref lines on to the rest of a chained hook:

```text
axl guard: PR #41's branch is being fixed by github.com/acme/infra/build-02/codex under follow-up axl-0c9f2b11; pushing now can race their push (warning only; push continues)
```

A guard installed before the pre-push hook existed gets it when you run
`axl install --git-guard` again.

A commit to `main` or `master` under a session that holds a task in the project (planning
or claimed, lease live) also gets one line per held task, since claimed work belongs in its
own worktree and branch. Another branch, a detached HEAD, or holding nothing adds nothing:

```text
axl guard: you hold axl-8a045c4c; work in its worktree, not on main (warning only; commit continues)
```

The hook lives where `git rev-parse --git-path hooks` says, so `core.hooksPath` and linked
worktrees (which share one hooks directory) are respected. A new hook is a small `#!/bin/sh`
script. An existing shell hook is chained: the guard's `# >>> axle >>>` block goes right after
its `#!` line, and the rest of the script runs as before. The hook is backed up first as
`<hook>.axl-backup-<UTC timestamp>`. A hook in another language, or one that is not
executable, is left alone (and neither hook is installed), and install prints the line to add
yourself. Each hook is recorded
in `~/.axl/install-manifest.json`. `axl uninstall --git-guard`, or a full `axl uninstall`,
takes the block out again, and deletes the hook if the guard created it.

The hooks run `axl guard pre-commit` and `axl guard pre-push`, which you can also run by
hand. They always exit 0.

During a real push to a known GitHub remote, the pre-push guard also sends a short-lived,
authenticated intent for each non-deletion branch update with a full local SHA. Axle accepts
it only when the session currently holds a task (or active follow-up) linked to that exact
PR repository and branch. The intent helps attribute a matching webhook that arrives before
the post-push report; it expires after 30 seconds. If Axle is unavailable or the remote cannot be
identified, the guard stays fail-open and an ambiguous webhook keeps the normal human pause.

### Claude Code statusline reader

```sh
axl install --statusline [--dry-run]
```

Opt-in. [Autonomy](superpowers/specs/2026-12-01-autonomy-design.md) wakes a Claude
subscription session only while its account is under the project's limit of its 5-hour and
weekly windows, and Claude Code passes those numbers only to its statusline. This sets
`statusLine.command` in `~/.claude/settings.json` to `axl statusline` and keeps every other
`statusLine` field (`padding`, `refreshInterval`, …). Your own statusline keeps working:
`axl statusline` runs your previous command with the same input and prints its output and
exit status unchanged. On the side it writes the `rate_limits` it was given to
`~/.axl/sessions/<pid>.limits`, and the bridge sends them with its next heartbeat. It makes no
network call, reads no credential (the account is a hash of `oauthAccount.accountUuid` in
`~/.claude.json`), and any problem on Axle's side is silent: your line is still printed.

It also writes the context Claude Code measured (`context_window`, which it passes only to
the statusline) to `~/.axl/sessions/<Claude session id>.ctx.json` (mode 0600, written to a
temp file and renamed; the sessions folder must already exist, Axle never creates `~/.axl`
from here): `{"session_id", "used_pct", "total_tokens", "at"}`, where `used_pct` is 100 minus
`remaining_percentage` (else `used_percentage`, else `current_usage` over the window) and
`at` is unix seconds. The Stop hook prefers it over its estimate from the transcript (see
[how full the context is](harnesses/claude-code.md#resuming-after-compaction)). Files older than
a day are swept by the bridge.

`axl statusline` itself takes an optional command, `axl statusline -- <command…>`: it runs
`<command…>` (joined by spaces, through `sh -c`) instead of the line the manifest recorded,
with the same stdin, and passes its stdout and exit status through byte for byte. Without a
command of either kind it prints a minimal line of its own, the model and the context in use
(`Opus · ctx 42%`).

The settings file is backed up first as `settings.json.axl-backup-<UTC timestamp>`, and your
previous `statusLine` is recorded in `~/.axl/install-manifest.json`. Running it again changes
nothing. `axl uninstall --statusline`, or a full `axl uninstall`, puts your `statusLine` back
(or removes it when you had none); a statusline you changed by hand since is left alone.
Without it, a Claude subscription session has no limit reading and autonomy never wakes it,
and the context reading for session handoffs is an estimate (or a third-party statusline's
file, when there is one).

## `axl login`

```sh
axl login <url> [--code CODE] [--no-browser] [--force] [--host NAME] [--yes]
```

Connects this machine to a server and saves the token. Use it when you want the connection
without configuring harnesses; `axl install` calls it for you.

| Flag | Meaning |
|---|---|
| `<url>` | The server, for example `https://axle.example.com`. Default: `AXL_SERVER_URL`, then `~/.axl/config.toml`, then `http://127.0.0.1:7420`. |
| `--code CODE` | Redeem a one-time code from **Tokens → Connect a machine**. |
| `--no-browser` | Print the approval URL instead of opening a browser. |
| `--force` | Switch to a different server than the one this machine is already connected to. |
| `--host NAME` | Name this machine instead of asking. |
| `--yes` | Take the suggested machine name without asking. |

Before it connects, login asks for this machine's name, suggesting one (see
[machine names](#machine-names)); press Enter to take it. If the server says another
machine already uses that name, login says so and asks for another one; without a terminal
(or with `--yes`) it stops with an error naming `--host`. A one-time code is not used up by
a refused name. The name is saved as `host` in `~/.axl/config.toml`.

When switching servers without `--code` and this machine already has a token, login first
asks the new server whether that token works there (as it does after
[`axl move`](#moving-to-another-server)); if so it keeps the token and only repoints. The
token is offered only over `https://`, to loopback, or over `http://` to the same host as
before.

Otherwise, without `--code`, login uses the device flow: the CLI prints a short code and
opens the server's approval page; you approve it in the web UI and the CLI picks the token up. See
[enrollment](security.md#enrollment) for how both paths work.

## `axl logout`

```sh
axl logout [--revoke]
```

Deletes `~/.axl/token`. With `--revoke` it also revokes that token on the server first, so
it stops working everywhere.

## `axl uninstall`

```sh
axl uninstall [--harness NAME]... [--service [--purge]] [--revoke] [--force]
axl uninstall --git-guard
axl uninstall --statusline
```

Removes what `axl install` added to each harness, using the manifest it kept. Edits you made
to those files are left alone. Without `--harness` it also removes every
[git guard](#git-pre-commit-guard) it recorded and puts back the statusline the
[statusline reader](#claude-code-statusline-reader) wrapped, and stops and removes the
[reviewer worker](#axl-reviewer) service (`axl service install --reviewer`). On a [fleet node](#axl-node)
it also drains the node, waits for its runs to finish, and removes the node service and the
Codex fleet profile (`~/.codex/axl-fleet.config.toml`); the node's settings and token stay.

| Flag | Meaning |
|---|---|
| `--harness NAME` | Only undo this harness (repeatable). |
| `--service` | Also stop and remove the local background service (and the reviewer worker). The database is kept. |
| `--purge` | With `--service`: also delete the local database. |
| `--revoke` | Revoke this machine's token on the server and forget it. |
| `--git-guard` | Only remove the git pre-commit and pre-push guards, in every repository they were installed in. |
| `--statusline` | Only put back the Claude Code statusline `axl install --statusline` wrapped. |
| `--force` | On a fleet node: remove the node service without waiting for its runs. |

## `axl wake explain`

```sh
axl wake explain --task <task-id>
axl wake explain --session <session-id>
```

Reads recent retained wake attempts for a task or session in the selected project scope.
Each row shows when the decision happened, its trigger, outcome, task/session, and the
stable reason when the wake was held, skipped, or refused (for example, `subagent working`,
or for a session the router passed over `unanswered`, `live_claim_cap: 3/3`, `live_plan_cap: 2/2`, `subscription_limit` or
the cap that held it; see [Concepts](concepts.md)).
Results follow the server's wake log retention setting; this command does not change wake
state. For the delegation record itself, use the MCP `delegation_list` tool with `session`.

## `axl status`

```sh
axl status
```

Prints one screen in sections: **Connection** (the server, whether it answers, the token,
the version, the local service when there is one), **This machine** (its name and where the
name comes from, and each live session), **Harnesses** (one row per harness found here; the
ones not found share a single `Not found` row), **Wake and handoff** (how idle Codex and
OpenCode sessions are woken, Codex's `multi_agent_v2`, the session-handoff driver) and
**Usage** (reporting on or off, billing kind, last report). Every value starts with a state
glyph and words: `✓` ok, `!` worth a look, `✗` a problem, `·` information. Under each problem
is a `fix:` line with the one command that fixes it, and the last line sums up. Sections are
separated by a blank line, and a long value wraps to the terminal's width (100 columns when
piped), its continuation lines indented to the value column:

Wake decisions and their hold reasons are recorded by the server and shown with the wake
history in the web UI; `axl status` reports the local wake channel and session state.

```text
Axle status
───────────
Connection
  Server     · https://axle.example.com
  Reachable  ✓ yes (/readyz)
  Role       ✓ all (holds the leader lease: background work runs here)
  Token      ✓ valid (laptop)
  Version    ✓ 0.1.13 (server and axl match)

This machine
  Host  · laptop (system host name)

Harnesses
  Claude Code  ✓ configured
  Codex        ✗ not configured
               fix: axl install --harness codex
  Not found    · Cursor, Grok Build, Kiro CLI

Wake and handoff
  Handoff driver  · none (you type /clear)

Usage
  Reporting    ✓ on
  Billing      · not reported yet
  Last report  · none sent yet

Summary: ✗ 1 problem. Run the fix above.
```

It exits 1 when any row has a fix and 0 otherwise; warnings (`!`) do not fail it. It is the
first thing to run when an agent cannot reach Axle. On a terminal it is coloured; see
[Colors and NO_COLOR](#colors-and-no_color).

The `role` line is the server process's role as its `/readyz` reports it (`web`, `worker`
or `all`) and, where background work runs, whether that process holds the leader lease now
(`not leading` says only that; another process may be taking over). A server older than this
`axl` does not report it, and the line is left out. A server that runs as a web and a worker
process (`axl serve`, role `all`) adds a `worker` line: `ready (holds the leader lease)`,
`ready (not leading)`, or a warning when the worker does not answer (the supervisor restarts
it; its reason is in the server log).

The `service` line is about the local `axl service` (a server on `127.0.0.1`). When the
configured server is remote, the service is not used: status says `not used (the server is
remote)` and gives no fix, even when a service is installed but stopped. With a loopback
server, a stopped service gets `fix: axl service start`.

The `version` line compares this `axl` with the server's. A server newer than this `axl` gets
the fix `axl upgrade`; this `axl` below the server's minimum client version says so, also with
`axl upgrade`.

## `axl doctor`

```sh
axl doctor
```

Checks that this machine can do agent work, one `pass`, `warn` or `fail` line per check, with
a `fix:` line under anything that needs attention:

| Check | Passes when | Otherwise |
|---|---|---|
| `git` | `git` is on the PATH | fail |
| each harness Axle configured or found | its CLI is on the PATH; for Claude Code `claude auth status --json` and for Codex `codex login status` exit 0 | fail with `claude auth login` / `codex login`; a Claude Code or Codex without its CLI on the PATH fails, another harness without one passes (it may run as an app) |
| `<harness> version` | the harness CLI is at least the minimum its configured model needs (Claude Code's `model` in `~/.claude/settings.json`, Codex's in `~/.codex/config.toml`) | warn; also warns when the CLI's version cannot be read |
| `gh` | `gh auth status` exits 0 | fail; warn when `gh` is missing |
| `disk` | 10 GiB or more free where `CARGO_TARGET_DIR` points, else in the current folder | warn under 10 GiB, fail under 2 GiB |
| repository tools | the tools the current repository's root needs are on the PATH: `Cargo.toml` → `cargo`, `go.mod` → `go`, `uv.lock` → `uv`, `package.json` → `node` plus `pnpm`, `yarn`, `bun` (from the lock file) or `npm` | fail |
| `server …` | the Connection rows of [`axl status`](#axl-status): the server answers, the token is valid, and this `axl` matches the server | as `axl status` reports them |

It exits 1 when any check fails and 0 otherwise; warnings do not fail it. The minimum CLI
version per model is a small table in `src/cli/doctor.rs` (`MODEL_MIN_VERSIONS`); today it
holds the oldest Claude Code and Codex the wake channels support, for every model.

## `axl codex`

```sh
axl codex [--account <name>] [codex args…]
```

Starts Codex so Axle can wake it when the managed app-server daemon (or its remote control)
is not available: it runs `codex app-server --listen ws://127.0.0.1:<free port>`, then
`codex --remote <url> "<opening prompt>" [codex args…]`, with `AXL_CODEX_APP_SERVER` set
for both. The prompt uses the `harness.codex.opening_prompt` setting and falls back to Axle's
built-in start instructions. A prompt of your own or any subcommand (`resume`, `fork`, `exec`, …) skips the opening prompt, since Codex takes one prompt. Flags and the current
working directory pass through to Codex; only `-c`/`--config` flags also go to the app-server.
The app-server's log (stderr) is appended to `~/.axl/logs/codex-app-server.log`, not the terminal.
It refuses to run under Conductor or T3 Code, whose own app-server owns the thread. Exits
with the TUI's exit code. `--account <name>` (or the default set with `axl account default
codex <name>`) runs both on that [account](#axl-account)'s `CODEX_HOME`, with
`AXL_ACCOUNT=<name>`; `--account default` is the normal `~/.codex`. See
[Codex: waking an idle session](harnesses/codex.md#waking-an-idle-session).

## `axl claude`

```sh
axl claude [--account <name>] [claude args…]
```

Starts Claude Code on one of this machine's [accounts](#axl-account). With `--account
<name>` (or a default set with `axl account default claude <name>`) it runs `claude` with
`CLAUDE_CONFIG_DIR` set to that account's dir, `AXL_ACCOUNT=<name>`, and
`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and `CLAUDE_CODE_OAUTH_TOKEN` removed, so the
session never falls back to another login. `--account default` is Claude Code's normal
`~/.claude`. An unknown name fails and lists the known ones, without starting Claude Code.
Every other argument goes to `claude` unchanged. Exits with Claude Code's exit code.

## `axl account`

```sh
axl account add <claude|codex> <name> [-- <login args…>]
axl account list
axl account reauth <claude|codex> <name> [-- <login args…>]
axl account default <claude|codex> <name|default>
axl account auto-switch on|off
axl account remove <claude|codex> <name> --yes
```

Several subscription accounts per harness on one machine, say a work and a personal
Claude plan. Each named account is a config dir of its own,
`~/.axl/accounts/<harness>/<name>/` (mode 0700), that `axl claude --account <name>` and
`axl codex --account <name>` hand to the harness as `CLAUDE_CONFIG_DIR` or `CODEX_HOME`.

- **`add`** creates the dir and runs the harness's own sign-in inside it: `claude auth login
  --claudeai` or `codex login`. Arguments after `--` go to that login (`-- --device-auth` for
  Codex on a headless host). Running `add` again on an existing account signs it in again.
- **`reauth`** signs an existing named account in through a temporary 0700 sibling directory,
  then promotes verified file-backed credential files. A failed or unverifiable login leaves
  the live credential files untouched. Claude on macOS is refused before login because its
  Keychain credential is not scoped to the staging path; use `claude auth login` in that
  account's normal config dir. Codex's current noninteractive status output has no stable
  identity, so Codex accounts are not duplicate-matched.
- **Shared config.** The dir links the non-credential config of the harness's normal dir, so
  what `axl install` set up there (Axle's plugin or MCP server, hooks, statusline) reaches
  every account: for Claude Code `settings.json`, `CLAUDE.md`, `skills`, `commands`,
  `agents` and `plugins` from `~/.claude`; for Codex `config.toml`, `AGENTS.md`, `prompts`
  and `skills` from `~/.codex`. Both harnesses write through the links, so a change made in
  any account lands in the shared file. Only entries that exist are linked, at `add` and at
  each launch; an entry the account dir already has is never replaced. Claude Code's
  `~/.claude.json` is per account, so an install in user-scope mode (`mcpServers.axle` in
  `~/.claude.json`) does not reach named accounts; the default plugin mode does.
- **Private per account:** credentials, `.claude.json`, sessions and history. `--resume`
  finds only that account's sessions.
- **Axle never reads, copies or sends the credentials.** `list` tells "signed in" from Codex's
  `auth.json` existing, or Claude Code's `.claude.json` naming an `oauthAccount`.
- **`default`** sets the account a launch without `--account` uses (`default` again goes back
  to the harness's normal login), in `~/.axl/accounts.toml`.
- **`remove`** runs the harness's own sign-out on the account (so a keychain entry goes too),
  then deletes its dir; the links go, the shared files they point to stay.

- **`list`** also shows each account's last limit reading on this machine and whether
  auto-switch is on. It warns when two Claude account names have the same stable login UUID;
  it does not print or save the UUID. Unknown identities are left ungrouped.
- **The name is shown in the UI.** A session's limit readings carry its account's name
  (never the credentials or the login's address), and the web UI shows it on the agent's
  row (`claude-code@mac · work`), on Autonomy's limit chips and holds, and as Usage's
  **Account** group. Pick a name that isn't private.

**Auto-switch (opt-in, off by default).** With `axl account auto-switch on`, a fresh `axl
claude` or `axl codex` without `--account` whose default account is at a limit starts on
another account instead, and says so in one line on stderr. "At a limit" means the account's
last 5-hour or weekly reading on this machine is at 95% or more and its reset has not passed.
The other account must be signed in and have a reading with room: the normal login first,
then the named ones by name. When none has, the default is kept. It never moves a resume (`--resume`, `-r`,
`--continue`, `-c` for Claude Code; `resume`, `fork` for Codex) or a launch with `--account`,
and never switches a running session. The readings are left in
`~/.axl/accounts/<harness>/.<name>.limits.json` by the statusline reader (Claude Code, `axl
install --statusline`) and the Codex bridge, while the harness has named accounts. Turning it
on prints a warning: rotating subscriptions to get past usage limits may break the provider's
terms (OpenAI's business terms ban configuring the service to avoid usage limits; Anthropic's
plan limits assume ordinary, individual use). It is off unless you turn it on.

**Limit readings per account.** While a harness has no named accounts its readings go
under the hashed account id as before. Once it has one, every account of it, the normal
login included, reports under a hash of `axl-account:<harness>:<name>` (never `default`), so
the server keeps the windows of each subscription apart. The statusline reader and billing
detection look in `CLAUDE_CONFIG_DIR` or `CODEX_HOME`
when those are set.

Accounts cover Claude Code and Codex. OpenCode is not supported: `axl opencode` shares one
OpenCode server, and so one login, across its chats.

## `axl copilot`

```sh
axl copilot [copilot args…]
```

Starts the GitHub Copilot CLI so Axle can wake it: on Copilot 1.0.100 or newer it runs
`copilot --ui-server --port <free port> [copilot args…]` with
`AXL_COPILOT_SERVER=127.0.0.1:<port>` set, so the hooks and the bridge find the server.
On an older Copilot, or one whose version cannot be read, it starts plain `copilot [copilot
args…]` (mail through the hooks, no idle wake) and says why. `--ui-server` and `--port` are
refused, since the launcher owns them. The server listens on loopback **without
authentication** while Copilot runs; on a shared machine use plain `copilot`. Exits with
Copilot's exit code. See
[GitHub Copilot CLI: waking an idle session](harnesses/copilot-cli.md#waking-an-idle-session).

## `axl opencode`

```text
axl opencode [opencode args…] [project-directory]
```

Starts OpenCode in a new Axle-managed session so Axle can wake that chat. It requires
OpenCode 2.0.0 or newer; `--session`, `--continue`, `-c`, and `--standalone` are refused
because the launcher owns session selection and prepares the session on the shared server.
The optional project directory is resolved before session creation, and the launcher starts
the TUI in that same directory. Other options are forwarded. See
[OpenCode: start a wakeable chat](harnesses/opencode.md#start-a-wakeable-chat).

## `axl config validate`

Validate a local workspace or project config file using the setting registry on the connected
Axle server:

```sh
axl config validate [path]
```

With no path, `axle.toml` in the current directory is checked. A file named `config.toml`
is checked as `.axle/config.toml`, against the project its directory belongs to (`AXL_PROJECT`,
the nearest `.axl`, else the git `origin`), so its schedules may name that project's standing
jobs. The command needs this machine's agent token (`axl login`) and talks to the configured
server, or to `AXL_SERVER_URL` when it is set.
Validation checks registered setting names and values and project-specific references; it
does not write a snapshot or change settings. A repo file can be validated before its project
is registered when it has no project-dependent references; schedules that name standing jobs
need the project to be registered first.

## `axl config bind|status|sync`

The workspace config repo, as the owner (like `axl registry`: with `AXL_ADMIN_SECRET`, else a
`github` owner grant approved in the browser):

```sh
axl config bind <owner/repo> [--branch <branch>] [--trust-merges] [--json] [--no-browser]
axl config status [--json] [--no-browser]
axl config sync [--json] [--no-browser]
```

`bind` reads the repository's id and default branch, stores the binding and syncs it once;
`status` shows the repo, branch, trust, the commit in force, the last synced commit, a queued
push, the last sync's error and how many changes wait for approval; `sync` reads the bound
branch's head now and prints `applied`, `unchanged` or `refused` with the reasons (`busy`
while another sync runs). See
[Configuration](configuration.md#the-workspace-config-repo).

## `axl check`

```text
axl check [--reason <rule-id>="why"]... [--skip <rule-id>]... [--review <codex|claude>:<clean|findings>] [--all] [--no-report] [--json]
axl check init --from-ci [--write]
```

Runs the guardrail rules in the repository's `.axle/rules.toml` on the branch's diff against
the merge-base with the default branch, and prints a table plus a "Guardrails" block for the
pull request body. Each rule is a shell command, given the changed files in the file
`AXL_CHANGED_FILES_FILE` names (and in `AXL_CHANGED_FILES` up to 64 KiB); a non-zero exit (or a timeout) blocks. See
[Guardrails](guardrails.md) for the rules file and what a rule sees.

A rule can instead `ask` a yes/no question about the diff. All the questions that apply go
to the local reviewer (`whoami`'s `review_local.reviewer`, run read-only as `codex exec` or
`claude -p` without tools, with `AXL_SESSION=off`) in two calls: the diff as it is, and without comment-only lines. A
"yes" in either blocks; "no" in both passes. With no reviewer allowed, a reviewer that is
missing or fails, an answer that does not parse, or a diff over 200 KiB, the question is
`skipped`: neither passed nor blocking. Answers are cached in `~/.axl/cache/check`.
`AXL_CHECK_REVIEWER=codex|claude|off` overrides the server's choice (for CI). See
[Guardrails: Questions](guardrails.md#questions).

It then runs the acceptance specs in `.axle/specs/`: by default only the file named for the
task whose short id is in the branch name (`.axle/specs/axl-1db6f3bf.toml` on
`feat/axl-1db6f3bf-x`), with `--all` every file. Each spec ends `pass`, `xfail`, `xpass` or
`fail`, shown in a table and an "Acceptance specs" block. See
[Acceptance specs: Running them](specs.md#running-them).

| Flag | What it does |
|---|---|
| `--reason <rule-id>="why"` | Override that blocking rule with a reason, shown in the table and the block. Repeat for each rule. |
| `--skip <rule-id>` | Do not run that rule; it shows as `skipped` with the note "skipped with --skip". An id that matches no rule prints one line on stderr and is ignored. Repeat for each rule. |
| `--review <reviewer>:<outcome>` | Record the local PR review result (`codex` or `claude`; `clean` or `findings`) with the check. |
| `--all` | Run every spec file in `.axle/specs/`, not only the branch's task's. |
| `--no-report` | Do not post the result to the Axle server (for CI). |
| `--json` | Print the result as JSON instead of the tables and the blocks; specs are under `specs`. |

- **Exit 1** when a rule blocks and has no reason, or a spec is `xpass` or `fail`; exit 0
  otherwise. Ctrl-C, SIGTERM, SIGHUP or SIGQUIT stops the running rule or reviewers (their
  whole process groups) and exits 128 plus the signal's number (130, 143, 129 or 131).
- **Fails open.** Outside a git repository, with no rules file and no spec file for the
  branch, with an invalid rules or spec file, or on an error in `axl`, it prints one line on
  stderr, skips what it could not check and exits 0.
- **Records the result.** It posts with the local Axle session when available. Otherwise it
  uses this repository's configured server and the enrolled machine token from `~/.axl`;
  the server records it on a task linked to the open PR branch or named by the branch's
  `axl-xxxxxxxx` short id. It prints one line on stderr saying which task it was recorded on,
  or why not. Recording never changes the exit code, and `--no-report` skips it. See
  [Guardrails: Recording](guardrails.md#recording).

### `axl check init --from-ci`

Drafts local `run` rules from GitHub Actions workflows in `.github/workflows/` and writes
`.axle/rules.toml.draft`. `--write` creates `.axle/rules.toml` directly when it is absent.
Both forms preserve any existing destination. The importer runs no workflow steps or
guardrail checks and exits 1 if reading, validation or writing fails. Review the draft
before enabling it. See [Draft rules from GitHub Actions](guardrails.md#draft-rules-from-github-actions).

## `axl worktree add`

```text
axl worktree add <short id> [--path <dir>] [--branch <name>] [--base <commit>]
```

Creates a linked git worktree for a task and prepares it from the checkout you run it in.
By default the worktree is `.worktrees/<short id>` under the main checkout (also when run
from another linked worktree) on a new branch named `<short id>` (`axl-1a2b3c4d`), started
from the default branch (`origin/HEAD`, else the first of `origin/main`, `origin/master`,
`main`, `master`). It does not fetch first.

| Flag | What it does |
|---|---|
| `--path <dir>` | Create the worktree here instead; a relative path is from the current directory. |
| `--branch <name>` | Check out this branch instead. A new name is created from the base; an existing branch is checked out as it is. |
| `--base <commit>` | Start a new branch from this commit or ref. Refused with an existing branch. |

After `git worktree add` it copies the ignored files `.worktreeinclude` and
`worktree.include` select, and symlinks the directories `worktree.shared_dirs` names (see
[Configuration: Task worktrees](configuration.md#task-worktrees-worktreeinclude-worktree)).
It prints the paths it copied and linked, never their contents.

- **Fails closed before it starts.** An existing destination, a bad short id or branch name,
  an invalid `[worktree]` table or `.worktreeinclude` line, or a selected path that escapes
  the repository, goes through `.git` or a symlink, exits 1 with every reason and creates
  nothing.
- **Never overwrites.** In the new worktree, a copy whose path is already there (a file the
  base branch tracks) or is not ignored, or a link whose path exists, is skipped and reported.
  The worktree and everything else stay; it exits 1 saying setup is incomplete and nothing
  was removed.
- **Records what it made.** `axle-worktree.json` in the worktree's own git dir
  (`git rev-parse --git-dir` inside it) marks it as made by Axle, with its short id, branch,
  base, source checkout, and the files copied, links made and steps that failed.

Without `axl`, `git worktree add -b <short id> .worktrees/<short id> origin/main` from the
project's own checkout makes the same worktree without the copies and links.

## `axl worktree cleanup`

```text
axl worktree cleanup preview
axl worktree cleanup run
```

Removes this repository's linked worktrees whose work is finished. Both commands make the
same decision for every worktree; `preview` prints it and changes nothing, `run` acts on it.
One line per worktree: `keep` / `remove` (`kept` / `removed` for `run`), the path, the branch,
the task's short id, and the reason.

A worktree is removed only when all of these hold:

- **It is Axle's.** It was made by [`axl worktree add`](#axl-worktree-add) (its
  `axle-worktree.json` matches its path and branch), or it is an older worktree that a task's
  recorded workspace names exactly: this host, this full path and this branch. Any other is
  `unknown` and kept.
- **The server's evidence is clear.** `axl` asks the server
  ([`GET /v1/worktree/evidence`](http-api.md#get-v1worktreeevidence), this project only) about
  the worktrees' tasks. Server unreachable, no project, no task for the short id, another task
  naming the same worktree or branch (`ambiguous`), or a task whose
  recorded workspace on this host is another path or another branch (`mismatch`), unless one
  of the task's PRs has this branch as its head: kept.
- **The work is finished.** The task is done, or its PR for this branch in the project's
  repository merged; or `worktree.cleanup.idle_days` is set and nothing happened for that
  many days (see [Configuration](configuration.md#task-worktrees-worktreeinclude-worktree)).
  Unset, idle cleanup is off.
- **Nothing is in use or unsaved.** Never the main checkout, the worktree you run it in, a
  `main`/`master`/default branch, a locked, detached or missing worktree, or a task held with
  a live lease. Never a worktree with staged, unstaged or untracked changes, or ignored files
  other than the copies `axl worktree add` made (unchanged since) and its shared-dir links.

`run` unlinks the shared-dir symlinks itself (never following them into the shared
directory), then runs `git worktree remove` without `--force`. If git refuses, the links are
put back, the worktree is kept and reported, and the command exits 1.

After removing a worktree, `run` deletes its **local** branch only when a merged PR of the
project's repository has exactly that head branch and its full head SHA is the branch's
current commit, no other worktree has the branch checked out or is rebasing or bisecting it
(`preview` reports the same), and git's old-value guard
(`git update-ref -d refs/heads/<branch> <sha>`) still matches. Otherwise the branch stays,
with the reason. It never deletes a default branch or a remote branch, and nothing runs in
the background.

## `axl watch`

```text
axl watch [--once | --rewake] (--session <id> | --session-from-hook)
```

The receiver for a harness Axle cannot wake from outside (Gemini CLI, Cursor, Grok,
Antigravity, and Claude Agent SDK hosts): the agent starts it as a background task, or a
hook runs it, and the harness wakes the idle session when it prints. See the harness
adapters design, ["Receiver lease"](superpowers/specs/2026-11-30-harness-adapters-design.md#receiver-lease-monitor-adapters).

It finds the session's file under `~/.axl/sessions/`, subscribes to the session's wake
stream and claims the session's receiver lease (`POST /v1/receiver`). Exactly one watcher
holds the lease, so each wake is printed once.

| Flag | What it does |
|---|---|
| (none) | A persistent monitor: prints each wake on stdout as it comes and keeps running. |
| `--once` | Prints the first wake on stdout and exits 0 (a one-shot background task). |
| `--rewake` | An `asyncRewake` hook: takes the lease over from an older waiter, prints the first wake on stderr and exits 2. |
| `--session <id>` | The session to watch. The Stop hook's reminder prints the command with it filled in, since a background task may not inherit the session's environment. |
| `--session-from-hook` | Find the session as a hook does: read the hook payload on stdin, then use the session file of the nearest ancestor process (with `AXL_SERVER_URL`, `AXL_TOKEN` or `AXL_FLEET_RUN` set, only if it is on the server that environment resolves). |

- **One watcher per session.** Without `--rewake`, a watcher that finds another live one
  holding the lease refuses to start: one line on stderr, exit 1.
- **Takeover.** The watcher renews every 10 s and checks the lease again before printing a
  wake. When another watcher has taken the lease over, it exits 0 without printing.
- **Harness gone.** It exits 0 when the harness process (the pid in the session file's
  name) exits.
- **Release.** On a clean exit (a wake printed with `--once` or `--rewake`, the harness
  gone, Ctrl-C, SIGTERM, or SIGHUP when its terminal goes away, as with `tmux kill-server`)
  it gives the lease up, so the next watcher is accepted at once and the session stops
  counting as wakeable. A watcher that was taken over releases nothing. A watcher killed
  outright (SIGKILL) cannot release: its lease lapses within 30 s, and the server then
  clears it and drops the session's `monitor` channel, so mail is never parked on it.
- **Gaps in the stream.** Each time the stream (re)connects, and whenever the server reports
  it lagged, the watcher asks the server (`POST /v1/receiver/pending`) whether direct mail
  newer than its cursor (`<pid>.watch_cursor`) would wake the session now. The server
  applies the router's own rules (paused wake-ups, quiet hours, the peer guards, no wake for
  project-wide mail, peer mail never pushed into a busy turn) and leaves out mail the hooks
  already showed. When it says yes, the watcher prints one line that names how many
  messages wait, with no peer-written text. Every print, a stream wake included, advances
  the cursor to the newest mail at that moment, so neither a reconnect nor the next watcher
  announces it again. An inbox wake from the stream (trigger `direct_message`,
  `human_reply` or `peer_message`, no task) whose mail a notice already announced prints
  nothing; a task wake always prints, and only mail announcements move the cursor. Mail
  to the session itself is recovered as the router would admit it. Mail to the agent is
  recovered only by the session the router woke for it (a `sent` wake-log row for that
  session): two sessions of one agent never both announce it, and agent mail the router
  never routed is left to its deferred and pending wakes. After a gap it recovers missed mail only: a missed review or CI wake
  on a task is picked up by the next hook or nudge, not by the watcher.
- **Fails open.** A server outage is retried quietly. With `--rewake`, every outcome but a
  wake exits 0, so the hook never blocks its harness.
- **What it prints** is the server's framed wake text, as the bridge would type it. Only the
  server decides what wakes a session; peer mail never steers a running turn.

When a monitor harness ends a turn with no watcher running, its Stop hook reminds the agent
once to start one (never when the harness is already continuing because of a Stop hook).
Grok Build's Stop hook does this: it asks for `axl watch --session <id>` as a persistent
`monitor` when none is among the turn's background tasks and the server has no live lease
for the session.
Antigravity works the same way with a one-shot watcher: its PreInvocation hook asks for
`axl watch --once --session <id>` as a background `run_command` when the server has no live
lease for the session, once until a watcher is seen again.

## `axl gemini`

```text
axl gemini [Gemini CLI arguments…]
```

Starts Gemini CLI with an initial prompt to start `axl watch --session-from-hook --once` in
the background and call `whoami`. Gemini receives the completed background output, handles
the wake, and re-arms the one-shot watcher. Install Gemini's MCP bridge and hooks first with
`axl install`; see the
[Gemini CLI guide](harnesses/gemini.md).

For Cursor's user-level MCP server, hooks and always-applied rule, see the
[Cursor guide](harnesses/cursor.md).

For Grok Build's MCP server, hooks, rules file and persistent `axl watch` monitor, see the
[Grok Build guide](harnesses/grok.md).

For the Kiro CLI's MCP server, hooks and steering file (mail at the next prompt, no idle
wake), see the [Kiro CLI guide](harnesses/kiro.md).

For the Devin CLI's MCP server, hooks and `AGENTS.md` block (mail during a turn and at the
next prompt, no idle wake), see the [Devin CLI guide](harnesses/devin.md).

For Antigravity's MCP server, hooks, rule and one-shot `axl watch` (the `agy` CLI and the
Antigravity App), see the [Antigravity guide](harnesses/antigravity.md).

For OpenClaw's `mcp.servers.axle` entry (pull only: mail is read with `fetch_inbox`), see
the [OpenClaw guide](harnesses/openclaw.md).

For OpenHands (Agent Canvas), whose plugin gives each conversation its own bridge and
pairs the hooks with it by workspace, and for the HTTP fallback, see the
[OpenHands guide](harnesses/openhands.md).

For Hermes Agent's `pre_llm_call` inbox preview hook, see the
[Hermes Agent guide](harnesses/hermes.md).

## `axl upgrade`

```sh
axl upgrade [--yes] [--no-install]
```

Works out how this `axl` was installed, prints the matching upgrade command, and asks before
running it:

| Installed with | How it is recognised | Command |
|---|---|---|
| Homebrew | The binary is in a Homebrew `Cellar` or under `/opt/homebrew/` | `brew upgrade reyemtech/tap/axle` |
| Shell installer | The binary is in `$CARGO_HOME/bin` (default `~/.cargo/bin`) and the installer's receipt `~/.config/axle-mcp/axle-mcp-receipt.json` exists (`$XDG_CONFIG_HOME` moves it) | the installer one-liner from [getting started](getting-started.md#1-install) |
| `cargo install` or `cargo binstall` | The binary is in `$CARGO_HOME/bin` and `$CARGO_HOME/.crates.toml` or `.crates2.json` lists `axle-mcp` | `cargo install axle-mcp --locked` |
| Anything else (a source build, a copied binary) | | none: it prints every channel's command and runs nothing |

| Flag | Meaning |
|---|---|
| `--yes` | Run the command without asking. Without a terminal and without `--yes`, it only prints the command. |
| `--no-install` | Do not run `axl install --refresh` after the upgrade. `AXL_NO_INSTALL=1` does the same. |

For the shell installer, `axl upgrade` downloads the installer to a temporary file first. A
failed or empty download stops it, unlike `curl … | sh`, which reports success when the
download fails. A command that fails or cannot be started (no `brew`, no `cargo`) exits
non-zero and says that `axl` was not upgraded.

It also shows the configured server's version and the oldest client it accepts, when the
server answers. After a successful upgrade, `axl upgrade` restarts this machine's managed
background service when it is running. A stopped or uninstalled service is left alone. If the
restart fails, the package upgrade remains successful and the output gives `axl service
restart` as the recovery command.

After a successful upgrade, `axl upgrade` runs the new binary's
[`axl install --refresh`](#refreshing-an-install) (the upgraded `axl` at the same path, or
Homebrew's `<prefix>/bin/axl`; never the old process's own code), so harness configs match the
new version. It never runs a full `axl install`. Then it ends with what to restart:

- harness configs changed: `Harness configs changed. Restart these harness sessions to load
  the new axl: Claude Code, Codex.`
- nothing changed: `No harness changes. Running sessions switch to the new axl in place within
  about a minute on Unix; restart a session only on other platforms, with
  AXL_BRIDGE_AUTO_REEXEC=off, or if its Axle tools look stale.`

A running session's bridge does not need that restart to run the new `axl`: it
[switches to it in place](#the-bridge-switches-to-a-new-axl-in-place) within about a minute.
Restart a session when its harness configs changed (the first message), or when its Axle tools
still look stale after the switch. A refresh that fails or cannot start is a warning, not a
failed upgrade: fix what it reports, then run `axl install --refresh`. `--no-install` or
`AXL_NO_INSTALL=1` skips the refresh.

### The bridge switches to a new axl in place

`axl bridge`, the stdio MCP server each harness session starts, notices a newly installed
`axl` and replaces itself with it (`execv`), keeping its process id, stdin and stdout, so the
harness keeps its MCP session and needs no restart. Unix only (macOS and Linux).

- **What it watches.** The file the harness started: `argv[0]`, looked up in `PATH` when it
  is a bare name (for Homebrew, `/opt/homebrew/bin/axl`, a symlink into the versioned
  `Cellar`). Once a minute it compares that file's real path, inode and modification time
  with what it saw at start. A changed file counts only once it is at least 3 seconds old
  and its `--version` answers within 2 seconds with a version other than the running one;
  anything else is taken as an install still in progress and looked at again a minute later.
- **When it switches.** Only at a safe point: no tool call in flight, no reply being written,
  no wake or session reset being delivered. While it waits (at most 10 seconds) it holds new
  requests in the pipe; still busy after that, it lets them through and tries again at the
  next check. Requests are never lost or cut: input read but not yet a whole line moves to the
  new process. Once the switch is committed, the bridge stops reading its wake stream; a wake
  or reset it already took but had not started is never started there, and the new process
  (or this one, if the exec fails) delivers it. A wake or reset the server publishes while no
  listener is reading is replayed to the next one, from the last position the server gave
  the old stream (`/v1/events?replay_from=…`, by the server's clock), and one already taken
  is never delivered twice. If that position is older than the server keeps events, the
  bridge logs that the gap's wake-ups are lost; unread mail still waits in the inbox.
- **What carries over.** A private file `~/.axl/sessions/<pid>.resume.json` (mode 0600, read
  once and removed by the new process) holds the client's `initialize`, the negotiated MCP
  protocol version, the Axle session id and the identity the bridge sends (host, harness,
  project, folder, server, scope), OpenCode's mapped chat sessions with when each was last
  active (an idle chat stays idle), any wakes or resets deferred during the switch, when the
  wake listeners stopped, each session's last stream position and the ids they recently
  took. The new process
  continues as the same Axle session (it heartbeats, it does not register a new one), answers
  the replayed `initialize` itself, and sends the client `notifications/tools/list_changed`
  so it lists the tools again. stderr shows `axl: switching the bridge in place from axl A to
  B` and then `axl: bridge switched in place from A to B`.
- **When it fails.** If the exec fails, the bridge keeps serving on the old binary, logs it
  once, and does not try that file again. If the new process cannot read the resume file, it
  still serves the pipe with a default `initialize` and a new Axle session. A process
  switches at most once per 10 minutes.
- **Turning it off.** `AXL_BRIDGE_AUTO_REEXEC=off` in the harness's environment for the MCP
  server; sessions then keep the old `axl` until they restart. See
  [configuration](configuration.md#bridge-and-hooks-axl-bridge-axl-hook).

A wake channel the bridge holds open (a Codex app-server connection, say) is opened again by
the new process. Just before the exec the bridge stops the `codex app-server proxy` it runs for
that connection (SIGTERM, then SIGKILL, at most 3 seconds in all), and sends SIGTERM to one a
connection still being opened holds, so no stray proxy is left; one it could not reap in time
is reaped by the new process (killed first if it is still running 5 seconds after the switch). Neither step can hold up
the switch.

### Version notices

The server advertises its version and the oldest client version it accepts (see
[HTTP API](http-api.md#versions)). `axl` reads those versions from the replies of the server
a command actually talks to: the URL `axl login` or `axl install --server` is given, this
machine's local service for `axl install --local`, the configured server for
`logout --revoke`, `uninstall --revoke` and `host rename`, and both the source and the target
of `axl move`. A command that talks to no server (`logout` or `uninstall` without
`--revoke`) is never checked, so an old `axl` can always clean up.

| The server | What `axl` does |
|---|---|
| runs a newer version that still accepts this `axl` | prints one line on stderr naming `axl upgrade` (once per command), and the command runs |
| needs a newer client than this `axl` | answers 426, and the command fails naming `axl upgrade` (`axl move` checks before asking for the owner's approval) |
| runs an older version | prints one line on stderr suggesting the server be upgraded (this machine's local service: `axl service restart`); never blocks |
| does not answer, or sends no versions | says nothing |

The bridge and the hooks never print these notices. When the server refuses this `axl` as too
old, every tool call answers with an error starting `axle unavailable: this axl (…) is older
than the server at … accepts` that asks the agent to have the human run `axl upgrade` and
restart the session.

The SessionStart hook's outdated notice asks the agent to ask the user whether to upgrade and,
only after a yes, to run `axl upgrade --yes`. Where the bridge
[switches in place](#the-bridge-switches-to-a-new-axl-in-place) (Unix, unless
`AXL_BRIDGE_AUTO_REEXEC=off`), it adds that no restart is needed unless Axle's tools still look
stale afterwards; elsewhere it asks for a restart. Hooks write one stderr line naming `axl upgrade` and still exit 0.

The bridge, the hooks, `axl watch` and `axl status` name the session in the `X-Axl-Session`
header, never in a URL. A server older than that header refuses those reads; the hooks then
write one stderr line saying the server is older than this `axl` and still exit 0, and
`axl status` shows the same reason. Upgrade the server before the agents (see
[Naming the session](http-api.md#naming-the-session)).

## `axl host`

```sh
axl host show
axl host rename <name> [--no-browser] [--reclaim]
```

`show` prints this machine's name and where it comes from (`AXL_HOST`, `~/.axl/config.toml`
or the system host name).

`rename` renames this machine. Its agents (those whose sessions use this machine's token)
move to the new name with their history, inbox and claims, and their old labels keep
working. The owner approves it: the CLI prints a code and opens the server's approval page
(the one `axl move` uses), or `AXL_ADMIN_SECRET` stands in for the approval. A name another
machine already uses is refused, and nothing changes. On success the name is saved as
`host` in `~/.axl/config.toml`.

A name a machine was renamed away from stays reserved for it, since the old name still leads
to that machine's agents. `--reclaim` takes such a name back, with the same owner approval:
the renamed machine's old agents stop answering to the name (they move to a retired name;
their ids still resolve to the renamed agents, and history, mail and claims stay), its local
projects stop being found under the name (they stay found under the name it was renamed to,
so a folder with the same path on this machine gets this machine's own project; an adopted
project stays reachable from the renamed machine too), the release
is recorded on the server, and the rename goes ahead. The renamed machine's still-running
bridges keep reaching its renamed agents and local projects. When this machine also works on
the agent the name leads to (the two machines share it), only this machine's sessions move
to the reclaimed name; the other machine keeps that agent. A name only this machine was
renamed away from is not another machine's: renaming back to it needs no `--reclaim` and
brings its old agents back. `--reclaim` never takes a name
another machine is using: that is refused as without it. It is also refused, and nothing
changes, when the renamed machine would lose its way to a local project: its harnesses still
send the old name, and under its new name another project holds the same folder (for
example a revoked machine's). The message names the machine and the project; choose another
name, or revoke that machine's token on the Tokens page first.

**Restart Claude Code, Codex and OpenCode afterwards.** A running bridge read the name when
it started and keeps sending the old one until its harness restarts. The server maps this
machine's old name to the new one, so its sessions keep working on the renamed agents
meanwhile. That holds across a re-login too: the old names belong to the machine, so a token
`axl login` mints afterwards (or the one it replaced) keeps them working. Without a token, `rename` only
changes the saved name.

### Machine names

The host part of every agent label (`<project>/<host>/<harness>`) is this machine's name.
Two machines with the same name would be one agent, sharing one inbox, claims and leases,
so each machine needs its own. The name is read in this order:

1. `AXL_HOST`, when set and not blank;
2. `host` in `~/.axl/config.toml`;
3. the system host name up to the first `.`.

`axl install` and `axl login` suggest a name for a machine that has none yet: on macOS its
Bonjour name (`scutil --get LocalHostName`, for example `MacMini`), elsewhere the short host
name. A machine installed before machine names existed has no `host` saved; it keeps its
system host name, so its agents keep their identity, until you rename it. `axl status`
suggests a rename when that name is a generic one such as `Mac` or `MacBook-Pro`. Names use
letters, digits and `. _ : @ -`, at most 64 bytes; anything else becomes `-`.

## `axl db backup`

```sh
axl db backup <path> [--no-browser]
```

Writes a consistent, self-contained copy of a SQLite server's database to `<path>`, safe
while the server runs ([back up and restore](deploy/backup.md)). It never overwrites:
an existing `<path>` is refused, so give each backup a new name (a date stamp works).

- **Without `DATABASE_URL`** it downloads the backup from the current server (`axl --server
  <name>`, `AXL_SERVER_URL`, or the one `axl server use` chose) through
  [`GET /v1/admin/backup`](http-api.md#moving-data-v1admin). That needs the owner, never an
  agent token: `AXL_ADMIN_SECRET` when it is set in your shell, otherwise the CLI prints a
  code and opens the approval page (the one `axl move` uses) for a `backup` grant. This
  works the same for a server on this machine, in Docker or in Kubernetes.
- **With `DATABASE_URL`** set to a `sqlite:` URL it copies that database file directly
  (`VACUUM INTO`), without a server and without running migrations.

The copy is written to `<path>.part`, checked against the server's size and SHA-256, and
renamed to `<path>` only when complete; on any failure nothing is left behind. The finished
file is then opened and checked with `PRAGMA integrity_check`, and the command prints its
size, SHA-256 and schema version (the highest migration it holds). A PostgreSQL server
answers 501 and a PostgreSQL `DATABASE_URL` is refused: back those up with `pg_dump` as a
superuser ([Postgres backups](deploy/backup.md#postgres)).

## `axl effects`

```sh
axl effects list [--json] [--no-browser]
axl effects retry <effect-id> [--json] [--no-browser]
```

Lists effects whose retry is due, whose lease expired, or that reached their attempt limit.
Automatic retries use capped exponential backoff; attempt limits depend on the effect kind.
Retry requeues eligible dead effects; the kind-specific handler rechecks current domain state
before performing its side effect. A stopped event sink must be approved again in Registry.
One-shot manual engine API sends are excluded because replaying their idempotency key must return
the original result rather than repeat the action. `list` prints the reason under each dead
effect that cannot be retried, and `--json` carries it as `retryable` and `retry_refusal`
(the same fields as `GET /v1/admin/effects`). Commands act as
the owner using `AXL_ADMIN_SECRET` when set,
otherwise a one-hour `effects` grant approved in the browser. The same list and retry action
are available under **Engine → Effects** in the web UI.

## `axl github`

```sh
axl github app create [--org ORG] [--name NAME] [--webhook-url URL] [--workflows] [--print] [--no-browser] [--new]
axl github app sync [--check] [--webhook-url URL] [--no-browser]
axl github repos sync [--installation ID] [--json] [--no-browser]
axl github token [--merge [--workflows]] [--org ORG] [--token-stdin] [--print] [--no-browser]
axl github status [--json] [--no-browser]
axl github revoke <id> [--no-browser]
```

Connects the current server (`axl --server <name>`, `AXL_SERVER_URL`, or the one `axl server
use` chose) to GitHub ([GitHub credentials](delivery.md#github-credentials)). Every command
acts as the owner, never with an agent token: `AXL_ADMIN_SECRET` when it is set in your
shell, otherwise the CLI prints a code and opens the approval page (the one `axl move`
uses) for a `github` grant, which opens only the GitHub credential routes
([`/v1/admin/github`](http-api.md#github-credentials-v1admingithub)). Storing needs
`AXL_SECRET_KEY` on the server; without it the commands stop before opening anything,
unless you pass `--print`. The approval code and instructions go to stderr, and with
`--print` so does every note, so stdout carries only the `--json` document or the `--print`
env lines and can be piped or redirected as is.

**`axl github app create`** registers a GitHub App for Axle through GitHub's manifest flow:

1. It starts a page on `127.0.0.1` and opens it; the page sends Axle's App manifest to
   GitHub's new-App form (yours, or the organization's with `--org`). The manifest holds
   the permissions (Metadata read, Contents and Pull requests read and write, Checks read,
   Commit statuses read and write, Deployments read, Merge queues read, Dependabot alerts read,
   and Code scanning alerts read; Workflows read and write with
   `--workflows`, without which the App cannot merge PRs that change `.github/workflows/`,
   and the command says so), the webhook events, the webhook URL, and the install callback
   (`/v1/forge/github/install/callback` as setup URL and OAuth callback, with "request
   user authorization during installation" and "redirect on update" on), through which the
   server learns who installed the App.
2. You click **Create** on GitHub. GitHub sends the browser back to the local page with a
   one-time code; a redirect that does not carry the request's own `state` is ignored.
3. The CLI exchanges the code with GitHub for the App's ID, private key and webhook secret,
   and its OAuth client ID and secret, and sends them to the server, which stores them
   sealed and reads the App's installations. With `--print` it prints them as
   `AXL_GITHUB_APP_ID=…`, `AXL_GITHUB_APP_PRIVATE_KEY='…'`, `AXL_GITHUB_WEBHOOK_SECRET=…`,
   `AXL_GITHUB_APP_CLIENT_ID=…` and `AXL_GITHUB_APP_CLIENT_SECRET=…` instead, for your own
   secret store (Vault, a Kubernetes Secret), and stores nothing.
4. It opens the App's **Install** page: install it on the repositories of your projects.

When the server already has an App (stored, or `AXL_GITHUB_APP_ID`), `create` does not make
a second one: it says so and runs `axl github app sync` instead, with the same
`--webhook-url` and `--no-browser`. Pass `--new` to create another App anyway.

GitHub hands the App's secrets out only once. If the server refuses them after GitHub has
created the App, the CLI saves them, the OAuth client too, to `~/.axl/github-app-<id>.env` (readable only by you)
and says how to go on: set them on the server as env vars, or delete the App on GitHub and
run the command again. Delete the file once they are stored.

The webhook URL is the server's `AXL_GITHUB_WEBHOOK_URL` when set, else `AXL_PUBLIC_URL`
(when set on the server), else the server URL the CLI uses, plus `/v1/forge/github/webhook`;
`--webhook-url` replaces it. A `localhost` or
`127.x` URL is sent inactive, with a warning, since GitHub cannot reach it. GitHub App
names are unique: the default is `Axle <org>` (or `Axle bot`); pass `--name` or change it on
GitHub's form. The CLI waits 10 minutes for GitHub.

**`axl github repos sync`** lists the repositories of every App installation bound to the
server's scope (or only `--installation ID`) and records them as projects
(`POST /v1/admin/github/repos/sync`): a new repository becomes a project with no delivery
stages, an agent's project of the same repository is linked rather than duplicated, and a
repository the installation no longer lists is marked no longer visible, never deleted
([projects from the App](delivery.md#github-credentials)). It prints one row per
installation: created, linked, refreshed, gone, back, renamed (a repository listed under a
new name, recorded as an alias of its project) and skipped `local/` keys, and whether
the listing was read to its end. An incomplete listing (a rate limit, a failed page, more
than 3,000 repositories) is flagged and marks nothing gone; run the command again later.
`--json` prints the server's answer (`{"accounts": [...]}`). The server also runs this sync at
start, after installation webhooks, and hourly; `axl github app sync` syncs the App's
settings, not its repositories.

**`axl github app sync`** brings the server's App in line with what Axle asks for, as
GitHub sees it ([keeping the App in sync](delivery.md#keeping-the-app-in-sync)). The server
reads the App with its own key (`GET /app`, `GET /app/hook/config`, and the installations
bound to it), then:

1. **Webhook.** It pushes what differs itself (`PATCH /app/hook/config`) and prints each
   change: the URL (`--webhook-url`, else the server's `AXL_GITHUB_WEBHOOK_URL`, else
   `AXL_PUBLIC_URL` plus `/v1/forge/github/webhook`; without any of them the URL is not
   checked), the content type (`json`), and the server's
   webhook secret when GitHub has none. GitHub masks a secret it has, so a different one
   is not detected.
2. **Permissions and events.** GitHub has no API to change these, so the command prints
   each one missing (a higher level than asked for counts as having it), prints and opens
   the App's **Permissions & events** page
   (`<github>/settings/apps/<slug>/permissions`, or
   `<github>/organizations/<org>/settings/apps/<slug>/permissions` for an organization's
   App), and waits for Enter while you add them and click **Save changes**. It then reads
   the App again.
3. **Installations.** GitHub asks each installation's admin to accept new permissions. For
   every installation bound to this server that has not, it prints and opens its settings
   page (`<github>/settings/installations/<id>`, or
   `<github>/organizations/<org>/settings/installations/<id>`), where **Review request**
   accepts them, waits for Enter, and checks once more.

It ends with "GitHub App <slug> is in sync" or what is still missing. Without a terminal
on stdin it does not wait: it prints and opens the pages and checks again at once.
`--no-browser` prints the pages without opening them.

`--check` changes nothing and opens nothing: it prints what differs and exits **0** when
the App is in sync and **3** when it is not (any error exits 1). `sync` without `--check`,
and `create` when it hands off, also exit 3 while something is still missing.

**`axl github token`** stores a fine-grained personal token: the read token, or with
`--merge` the token that writes (merges, review requests, retargets). It opens GitHub's
new-token form with the name, a 90-day expiry and the permissions Axle needs already
filled in, the same ones as the web UI's create links: Issues, Organization projects, Pull
requests, Contents, Commit statuses, Deployments, Dependabot alerts and Code scanning alerts
(read) for the read token, Contents,
Pull requests and Issues (write) for the merge token, with no Checks (GitHub's form has none for fine-grained tokens) and no
Metadata (always granted) ([the token](delivery.md#the-token), [the merge token](delivery.md#the-merge-token);
`--org` sets the resource owner, `--workflows` adds Workflows to a merge token). Choose the
repositories of your projects, click **Generate**, and paste the token into the hidden
prompt. The server checks it against every project repository (reads; for a merge token,
also writes to PR #0 and issue #0, which never exist, so nothing changes: a refusal names the missing
permission, and any other answer leaves the write permission "not confirmed" until the
first real write; a read that answers 404 on a visible repository is reported "likely
missing", since GitHub answers 404 to a token without that permission) and stores it
sealed, even
when it lacks something, so you can fix the token on GitHub without pasting it again. The
CLI prints each repository's result:

```text
acme/web: every permission Axle needs
acme/api: lacks Deployments: read
Stored the read token …WXYZ; status: axl github status
```

`--token-stdin` reads the token from stdin instead (for scripts; nothing is opened). Without
a terminal and without `--token-stdin` the command stops and says so. `--print` checks the
token, stores nothing and prints `AXL_GITHUB_TOKEN=…` (or `AXL_GITHUB_MERGE_TOKEN=…`). The
token is never taken as an argument.

**`axl github status`** shows the server's GitHub setup, then per project repository: the
credential that reads and the one that writes (`app:installation/7`,
`pat:stored/read/…`, `env:AXL_GITHUB_TOKEN`), the permissions each lacks (from the App
installation's grants or the stored token's check, through the one capability check in
[what each credential can prove](delivery.md#what-each-credential-can-prove); `unknown` for an
env token; "not confirmed" for what the check could not prove), and under **Problems** a
`<repo> (read|write) fix: …` line that names where to fix what a lane lacks, or how to
check an env token, the read
credential's rate limit, webhook health over the last day (`healthy` or `unhealthy` with the last delivery and
failure, from the deliveries of the installation that reads the repository and of its
projects' repository webhooks; `not set up` when none arrived) and when
Axle last observed a PR there. Problems (a suspended installation, a token GitHub rejected,
a token stored under another `AXL_SECRET_KEY`) are listed under it, followed by the stored
credentials (id, kind, `…last4`, status; never a secret) and the App's installations. It
reads the App's installations first. On a terminal the repositories are a table;
`--json` prints the server's answer.

**`axl github revoke <id>`** revokes a stored credential (its sealed value is wiped); the id
comes from `axl github status`.

A credential stored while the server's GitHub source is off (it started with no GitHub
credential at all), or a writing one while it started without one that writes, is used from
the server's next restart; the CLI says so. Replacing a stored App or token takes effect
without a restart.

## `axl sources`

```sh
axl sources add <owner/repo[@ref][:path]> (--workspace | --all | --project <key>...) [--mode auto|serve|install] [--replace] [--json] [--no-browser]
axl sources list [--json] [--no-browser]
axl sources refresh <owner/repo> [--json] [--no-browser]
axl sources remove <owner/repo> [--json] [--no-browser]
axl sources validate <owner/repo[@ref][:path]> [--json] [--no-browser]
axl sources disable <owner/repo> [--skill <name>] [--project <key>] [--json] [--no-browser]
axl sources enable <owner/repo> [--skill <name>] [--project <key>] [--json] [--no-browser]
```

Subscribes the current server to [agent context sources](sources.md): GitHub repositories of
Agent Skills and Claude or Codex plugins. Like `axl registry`, every command acts as the
owner: `AXL_ADMIN_SECRET` when it is set in your shell, otherwise a `github` owner grant you
approve in the browser.

- **`add`** resolves `@ref` (a branch, tag or commit; the default branch without one) to a
  commit, reads the layout under `:path` (the repository root without one) there, and
  subscribes at that commit with the `review` policy. It prints the source, the skills found
  and the parts it dropped. When the source holds code (hooks, servers, agents, binaries),
  the install waits for your approval in Needs you; Axle never runs it. Say where it applies:
  `--workspace` for every project in the workspace, `--project <key>` (a project key such as
  `github.com/acme/web`, repeatable) for some. `--all`, "all my projects", writes the same
  as `--workspace` until workspaces have members. `--mode` is `auto` (the default: serve
  skills, ask before installing anything that runs code), `serve` or `install`. Run on a
  repository you already have, it sets the new ref, path and mode and widens where it
  applies; its policy and commit stay. The ref's head then goes through the same poll as
  `refresh`: a `review` source, or an `auto` one the rules refuse, gets an update card in
  Needs you, and a `pin` source does not move. With `--replace`, where it applies is set to
  exactly the scope you give instead of widened, so `--replace --project <key>` narrows an
  `all` source to that project (and turns its auto-install off); see
  [narrowing a source](sources.md#narrowing-a-source).
- **`list`** shows each source with its ref, path, commit, mode, policy and where it applies,
  then the sources config files name, read-only, each with the file it comes from (`from` in
  `--json`: `axle.toml` or `.axle/config.toml`; `null` for one added here). Every entry of
  the workspace repo's `axle.toml` is listed, also one whose `applies_to` names only projects
  not registered yet. A file's source that a source added here takes the place of ends in
  `(not served: …)`, or `(not served in <projects>: …)` when it is shadowed in some of the
  projects it applies to only (`shadowed_in` in `--json`: `null`, `"all"` or the project keys).
  A file's source that names a `ref` adds `Follows <ref>`, with `update PR #N open` when Axle
  has an update PR open for it, or why Axle can't open one (`follows`, `update_pr`
  `{number, url}` and `warning` in `--json`; see
  [Update PRs](configuration.md#update-prs-for-sources-that-follow-a-ref)).
- **`refresh`** reads a source again at its commit, so new content never lands without you.
  An `auto` source is polled first, under the same rules as the hourly poll (trusted owner,
  markdown only). It prints what the poll did (`check.update` in `--json`):

  | `check.update` | Printed | Meaning |
  |---|---|---|
  | `applied` | `applied: the update serves now` | Applied, with a revert card. |
  | `review` | `update card opened for review` | An update card waits in Needs you. |
  | `at_head` | `already at the head of its ref` | The source serves its ref's head. |
  | `unchanged_path` | `the ref moved, but nothing under this source's path changed` | Behind its ref, with nothing to apply. |
  | `decided` | `behind its ref: you already rejected or reverted that head` | Not offered again until the ref moves. |
  | `gone` | `the repository moved or is gone: pinned at this commit` | Pinned, with a card to follow it again; the answer is still a success. |

  A source that changed while it was read (a pin, a revert or another refresh) answers 409:
  refresh again. For a `review` source, or an `auto` update that waits,
  it says when the ref has a newer commit, which waits for your review. It asks again for
  approval when the read holds code.
- **`remove`** unsubscribes.
- **`validate`** reads `owner/repo[@ref][:path]` as `add` would and saves nothing: push a
  skill or plugin layout to a branch and check what Axle keeps and drops before you add it.

- **`disable`** turns a subscribed source off for one project, as its Agent context page
  does; with `--skill <name>`, only that skill. `--project <key>` names the project (default:
  the project of the current directory). A source the workspace repo's `axle.toml` locks
  (`lock = ["source:<owner>/<repo>"]`) keeps serving; the page and `whoami` say the disable
  is ignored.
- **`enable`** turns it back on.

`--json` prints the server's answer (`/v1/admin/sources`).

## `axl registry`

```sh
axl registry add <owner/repo[@rev]> [--json] [--no-browser]
axl registry list [--json] [--no-browser]
axl registry refresh <owner/repo> [--json] [--no-browser]
axl registry disable <owner/repo> [--json] [--no-browser]
axl registry remove <owner/repo> [--json] [--no-browser]
axl registry secret <owner/repo> [--json] [--no-browser]
```

Subscribes the current server to [extension registries](extensions.md): GitHub repositories
with an `axle-registry.toml` at their root. Like `axl github`, every command acts as the
owner: `AXL_ADMIN_SECRET` when it is set in your shell, otherwise a `github` owner grant you
approve in the browser.

- **`add`** resolves `@rev` (a branch, tag or commit; the default branch without one) to a
  commit, reads `axle-registry.toml` there, validates it and stores its entries, each with a
  checksum covering its fields and any [pack file](extensions.md#project-packs). It prints
  the registry and its entries, every one marked
  **untrusted**: adding a registry installs nothing. Run on a registry you already have, it
  reads it again at the new revision and turns it back on.
- **`list`** shows each registry with its revision, commit, state and entries; an event
  sink's line ends with the event types it asks for (`events: task.changed, …`). Its delivery
  state per project is on the Registry tab.
- **`refresh`** reads the registry again at the revision it was added at. It is refused, and
  the last good read is kept, when the index is invalid or an entry changed while keeping
  its name and version.
- **`disable`** is the registry's kill switch: it stays subscribed and nothing from it runs.
  `add` turns it back on.
- **`remove`** unsubscribes; its history and audit rows stay.
- **`secret`** creates or replaces the registry's signing secret for its
  [remote fact and action calls](extensions.md#remote-facts-and-actions) and prints it once;
  the old secret stops working at once. It needs `AXL_SECRET_KEY` on the server.

`--json` prints the server's answer ([`/v1/admin/registry`](extensions.md#http-routes)).
Every change appends a row to the extension audit log.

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
`AXL_PROJECT`, the `.axl` file (with its path), the git `origin` remote (for a clone of a
local checkout, `clone of <path> → <key>`), or a local project for a folder with no remote. See [projects and identity](concepts.md#projects-and-identity).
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
is `busy`, `idle` or `unknown`, as the hooks last reported it. Claude Code
2.1.224 or later can be woken (`claude-socket`, through its inbox socket; see
[Claude Code: waking an idle session](harnesses/claude-code.md#waking-an-idle-session)),
and Codex 0.147.0 or later (`codex-app-server`; see
[Codex: waking an idle session](harnesses/codex.md#waking-an-idle-session)), and OpenCode
2.0.0 or later, per chat (`opencode-api`; see
[OpenCode: waking an idle session](harnesses/opencode.md#waking-an-idle-session)). In a
Claude Agent SDK host such as Conductor or T3 Code, Claude Code 2.1.105 or later uses the
`asyncRewake` Stop hook instead (`claude-monitor (asyncRewake in <host>)`; see
[Claude Agent SDK hosts](harnesses/claude-code.md#claude-agent-sdk-hosts-conductor-t3-code)).
When the rewake is off there, the line says why, for example
`wake: none (asyncRewake off in T3 Code: Claude Code 2.1.104 is older than 2.1.105)`. Qwen
Code, Goose, DeepSeek and OpenClaw sessions show `none` (`axl status` lists them as "pull only").
Kiro CLI, Devin CLI and OpenHands sessions show `none` too; `axl status` lists them as "mail through
its hooks (never woken when idle)".
Copilot CLI sessions also show `none` for now, even when started with `axl copilot`: the
`copilot-ui` channel is reported once the server can store it (see
[GitHub Copilot CLI](harnesses/copilot-cli.md#waking-an-idle-session)).
When Codex is found or installed, a `Codex multi_agent_v2` line shows Codex's multi-agent v2
flag: `on (set by axl)`, `on (yours)`, `off (yours)` or `not set` (see
[Codex: set up](harnesses/codex.md#set-up)). When a `codex` is on the `PATH`, a `Codex wake` line says whether this machine can wake
Codex sessions, and why not when it cannot; when OpenCode is installed, an `OpenCode wake`
line does the same for OpenCode chats:

```text
Codex wake     none: remote control off (run axl install --codex-remote-control); mail waits for the next turn (or start Codex with `axl codex`)
OpenCode wake  opencode-api (OpenCode 2.0.3, minimum 2.0.0)
```

A `Handoff driver` line says what clears a session run from this terminal in place after a
[session handoff](concepts.md#session-handoff): `herdr pane w1:p3, usable`; for tmux, that it
acts only with `handoff.driver = tmux` (unverified); else `none (you type /clear)`. Inside
herdr without herdr's Claude hook (`herdr-agent-state.sh`) it warns that Axle cannot verify
the pane and will ask you to type `/clear`.

A new Claude Code session can show `none` until one of its hooks has run after the bridge
started (an SDK session: until its first stop), and shows it again once its socket stops
answering. A session whose bridge talks
to a different server is listed as `another server (<url>)` and not asked about, so your
token only ever goes to the configured server. These lines are information only and never
carry a fix.

## `axl server`

```sh
axl server list
axl server add <name> <url>
axl server use <name>
axl --server <name> <command>
```

A machine can talk to more than one server, with one token per server. The server in
`server_url` is always there, under the name `default`, with its token in `~/.axl/token`;
a config from before named servers is exactly that one server and keeps working unchanged.
`add` records another server under `<name>` (letters, digits and `. _ -`, at most 64), whose
token lives in `~/.axl/tokens/<name>`. Connect it with `axl --server <name> login`.

`use` makes a server the current one: later commands, and the bridge and hooks of harnesses
started afterwards, talk to it with its token. Restart running harnesses to switch them.
`list` prints every server with its URL; `*` marks the one this command uses, and the notes
say which is `current`, its chosen scope and whether this machine has a token for it. On a
terminal it is a table with an `In use` column (`* yes`).

`--server <name>`, before the command, uses that server for that one command and changes
nothing on disk: `axl --server home status`, `axl --server home login`. An unknown name is
an error that lists the configured ones.

## `axl scope`

```sh
axl scope list
axl scope use <name>
axl scope bind <name>
axl --scope <name> <command>
```

A token is granted one or more scopes on its server, and each request names the scope it
runs in (`X-Axl-Scope`, see the [HTTP API](http-api.md#scopes)). With a single grant no
scope needs choosing. A token starts with the scope it was created in (the server's
`default`); an admin grants it others with [`axl token grant`](#server-and-tokens).

`list` asks the selected server which scopes this machine's token is granted; `*` marks the
one its requests name. `use` makes `<name>` the scope of the selected server's requests from
now on; it must be granted. `bind` records the current repository (its git top level, else
the current directory) in `~/.axl/projects.toml` with the selected server and `<name>`, so
sessions started in it use that server and scope whatever the current server is. The file
is this machine's own; unlike `.axl`, it is not committed.

The scope of a request is `--scope`, then the repository's binding, then the scope chosen
with `use`. The server is `--server`, then the binding, then `current`.

## `axl service`

```sh
axl service install [--port PORT]
axl service uninstall | start | stop | restart | status | logs
axl service install --node
axl service uninstall | start | stop | restart | status | logs --node
axl service install --reviewer
axl service uninstall | start | stop | restart | status | logs --reviewer
```

Runs the server in the background on this machine: a launchd agent
(`com.reyemtech.axle`) on macOS, a systemd user unit (`axle.service`) on Linux. It starts at
login and listens on loopback, port 7420 unless `--port` says otherwise (the port is
remembered for later installs).

With `--node`, every subcommand acts on the [fleet node](#axl-node) daemon's unit instead: a
launchd agent `com.reyemtech.axle.node` or a systemd user unit `axle-node.service` running
`axl node run`, beside the server's unit. It needs `axl node enroll` first, keeps the
installing shell's `PATH` (so it finds `claude`, `codex`, `git` and `gh`), and logs to
`~/.axl/logs/node.log`. It has no port and no database.

With `--reviewer`, every subcommand acts on the [local reviewer](#axl-reviewer)'s unit: a
launchd agent `com.reyemtech.axle.reviewer` or a systemd user unit `axle-reviewer.service`
running `axl reviewer`. Like the node unit it keeps the installing shell's `PATH` (so it
finds `git`, `codex` and `claude`), has no port and no database, and logs to
`~/.axl/logs/reviewer.log`.

| Subcommand | Meaning |
|---|---|
| `install` | Install the service and start it. |
| `uninstall` | Stop and remove the service. The database is kept. |
| `start`, `stop`, `restart` | Control it. |
| `status` | Show whether it is running. |
| `logs` | Print the end of `~/.axl/logs/axl.log`. |

The unit runs `axl serve`, which supervises two processes, the web server and the worker
([process roles](architecture.md#process-roles)); the service manager sees one. Their lines
in the log start with `[web]` and `[worker]`. The worker listens on a free loopback port (its
`starting on` line in the log names it).

## `axl node`

```sh
axl node enroll --code CODE [--name NAME] [--server URL]
axl node run
axl node status
axl node drain | undrain
```

Runs this machine as a [fleet node](fleets.md): it takes queued fleet runs from one Axle
server and works each with Claude Code or Codex headless, with the machine's own harness
login.

| Subcommand | Meaning |
|---|---|
| `enroll` | Redeem a node code from the Fleet page's **Connect a node**. Writes `~/.axl/node.toml` (settings) and `~/.axl/node-token` (mode 0600). `--name` defaults to the host name; `--server` to `AXL_SERVER_URL`, else this machine's current server. Enrolling again keeps the other settings. |
| `run` | The node daemon, in the foreground: what `axl service install --node` runs. It heartbeats every 30 seconds, claims runs on a hint or every 30 seconds, and starts each in its own process group. Stops on `SIGTERM` or Ctrl-C, stopping its runs. One daemon per work root: a second exits with an error while the first holds `<work root>/.node.lock`. |
| `status` | The node's settings and what the daemon last reported: harnesses and their sign-in, recipe capabilities and pending destroy retries, runs at work, draining. |
| `drain`, `undrain` | Stop taking new runs (running ones finish), or take them again. The same as **Drain** and **Undrain** on the Fleet page. |

The daemon runs hidden subcommands of its own: `axl node exec-run --run R` (one run; the
claim, with the run's token, arrives on its standard input; inside a container or a recipe's
environment the node settings come with it), `axl node exec-recipe --run R` (one run with
the node's recipe: create, start, destroy) and `axl node git-credential` (the run's git
credential helper, and `--print-token` for its `gh` wrapper). `status` also shows the
node's executor and any recipe run whose `destroy` has not succeeded yet, including its
persisted retry count and next due time. See
[Fleets](fleets.md) for `node.toml`, the [executors](fleets.md#executors-local-docker-kubernetes-or-a-recipe)
(a Docker node needs `claude setup-token` run once before its first run), the permission
profiles and what a run does.

## `axl reviewer`

```sh
axl reviewer [--once] [--repo PATH]... [--reviewer codex|claude]
```

The local review worker for [`review.source`](configuration.md) `local` or `either`: it
claims review jobs from the server with this machine's agent token
([`/v1/review-jobs`](http-api.md#local-reviewer-v1review-jobs)), reviews each pull request
head, and posts the findings as a receipt. The server never gives it a job of a task its own
agent claimed.

For each job it finds a local checkout of the job's repository (a `--repo` path, the current
directory, then the repositories `axl scope bind` recorded, whichever has that repository as
its `origin`), fetches the head and base commits if they are missing, and checks the head
out in a detached worktree under the temporary directory, with git hooks off. There it runs
`codex review --base <base sha>`, or Claude (`claude -p`, no tools) on the diff, with
`AXL_SESSION=off`, for at most 30 minutes, renewing the job's lease every 3 minutes. It
reads the findings from the reply (severity `P0`–`P3`, title, body, path and line; paths are
made relative to the repository), posts them, and removes the worktree, also when it is
stopped mid-review. It never pushes and never changes the checkout's working tree or
branches.

It fails closed: a receipt with no findings is posted only when the reviewer exited 0 and
said so plainly. For Codex that is a `[P0]`–`[P3]` finding list, or a final message such as
"no actionable bugs found" with no finding markers in it; Claude is asked for a JSON object
`{"findings": [...]}` and anything else is refused. A reply that is neither counts as a
failed review: no receipt, its first lines go to the log, and the worker backs off.

A job it will not run (no checkout of the repository here) goes straight back to the queue
for another worker. A review that fails, times out, gives a reply it does not recognise, or
loses its lease (a push moved the PR on) gets no receipt; its lease lapses after 10 minutes,
and the failed attempt counts towards the job's limit. Either way this worker does not try
that job again: its claims leave out every job it already tried in the last 24 hours (at
most 256, the oldest dropped first; once full, it claims only jobs after the last one it
took, starting from the head again when it reaches the end). A job no worker claims within 24 hours of being queued
fails at the next claim, and its queue row is dead-lettered with reason `unclaimed`. With no job, or after a
job it could not review, it waits 15 seconds, doubling to 5 minutes, before the next claim.

| Flag | Meaning |
|---|---|
| `--once` | Take at most one job, then exit: 0 when there was none or its receipt was posted, 1 otherwise. |
| `--repo PATH` | A checkout to look for a job's repository in first; repeat for several. |
| `--reviewer codex\|claude` | Claim only jobs that ask for this reviewer (`review.local_reviewer`), leaving the others to their workers. |

`axl service install --reviewer` runs it in the background ([`axl service`](#axl-service)).

## `axl engine`

The delivery engine's decision log, shadow comparisons and rule owners, from
`/v1/engine/*` on the current server ([HTTP API](http-api.md#delivery-engine-v1engine)).

```sh
axl engine activity [--repo owner/name] [--pr N] [--rule ID] [--outcome pending|done|failed|skipped] [--limit N] [--cursor C]
axl engine shadow [--repo owner/name] [--rule ID] [--limit N] [--cursor C]
axl engine rules [--project KEY]
axl engine set-rule RULE engine|shadow [--project KEY]
```

`activity` prints one decision per line (when, PR, rule, decision and outcome, reason),
newest first; `shadow` prints the counts by verdict, then one comparison per line. When
there are more rows, the last line is `more: --cursor <C>`: run the command again with it.
`rules` prints each rule, who acts for it and why. These read with this machine's agent
token (`AXL_TOKEN` overrides it).

`set-rule` sets who acts for an embedder's rule, in the owner's defaults or with
`--project` in that project's settings. It needs the owner: set `AXL_ADMIN_SECRET`.
Built-in rules always run on the engine and are refused.

## `axl report`

```sh
axl report released <version> [--sha <commit>] [--url <page>] [--task <id>]... [--project <key>] [--soft]
axl report deployed <environment> <version-or-sha> [--url <page>] [--project <key>] [--soft]
```

Tells Axle that a version was released or deployed, so the tasks it ships move to
**Released** or **Deployed** ([generic signals](delivery.md#released-and-deployed-generic-signals)).
`--task` takes a task id or an `axl-` short id and repeats; `--sha` names a merge commit (7
to 40 hex digits). A deploy names a released version, or a merge commit SHA.

| Environment | Path |
|---|---|
| `AXL_DELIVERY_URL` and `AXL_DELIVERY_SECRET` set | The project's signed webhook (the URL names the project; `--project` is not sent). Each report sends a fresh `X-Axl-Delivery` id. |
| neither set | `POST /v1/delivery/report` with this machine's agent token (`AXL_TOKEN` or `~/.axl/token`) and the project from `--project`, `AXL_PROJECT`, `.axl` or the git `origin`. |
| only one set | An error naming the missing variable. |

It prints the server's line, for example `released v1.4.2: 3 tasks moved to Released`,
`deployed production v1.4.2: 2 tasks moved to Deployed`, `deployed staging v1.4.2: 2 tasks
noted` or `released v1.4.2: 0 tasks moved (unmatched)`, and exits 0. A refused field, an
unknown project or an unreachable server is a message on stderr and exit 1; each request
gives up after 10 seconds. With `--soft` any error is one stderr line,
`axl: report failed (ignored with --soft): <reason>`, and exit 0, so a deploy script never
fails because Axle is down.

## Moving to another server

```sh
axl move
axl move --from local|URL --to URL|local --yes [--stop-source] [--no-browser]
axl move --from local|URL --to URL|local --merge [--dry-run] [--yes]
```

`axl move` copies every record from one Axle server to another: this machine's local
server to a server URL (say, a team Postgres deployment), a server URL to this machine's
local service, or one server URL to another. Without flags it asks:

```text
From:
  1) This machine's local server
  2) A server URL
To:
  1) A server URL
  2) This machine's local service
```

What it does, in order:

1. **Checks both servers.** Both must answer, run the same Axle version with the same
   migrations, and accept you as their owner. The target must be empty (no projects,
   agents, sessions, tasks, messages, settings or any other record; tokens are the one
   exception, as a fresh local service already holds this machine's own token), unless
   you merge into it (see [Merging into a server that has data](#merging-into-a-server-that-has-data)).
   With `--to local` and no local service running, it installs and starts one.
   If an explicit `--from local` source advertises no version or an older version, an
   interactive move offers to restart the managed local service before asking either owner
   for approval. It restarts only a service manager unit that reports `Running`, then waits
   for `/readyz` to report the current or a newer version. Declining, an unavailable service
   manager, or a timeout stops the move before creating a grant; run `axl service restart`
   and retry. `--yes`, `--dry-run`, URL sources, and manually launched servers never trigger
   this restart.
2. **Copies everything.** The source's export streams straight into the target's import,
   which runs in one transaction: either every record arrives with its id, timestamps and
   history, or nothing does. A record that clashes with one already on the target stops the
   whole import.
3. **Verifies the counts**, table by table: the target checks them before it commits and
   reports them, and `axl move` compares them with what the source sent.
4. **Asks "Point this machine at the new server?"** and, on yes, does what
   `axl install --server URL --force` does. This machine's token moved with the data, so it
   keeps working without signing in again. If the source was this machine's local service,
   it offers to stop it (its database is kept).

The source is never changed: it stays as your rollback, and nothing is deleted. Point
machines back at it to undo the move. Records written to the source after the copy stay
there; `axl move` says how many.

**Owner approval.** For each server, `axl move` shows a code and opens the server's
**Approve a move** page (`/ui/move-grant`), where whoever can sign in to that server's web
UI types the code and approves. The approval lasts one hour and works only for moving data,
never as an agent token. For scripts, set `AXL_MOVE_FROM_SECRET` and `AXL_MOVE_TO_SECRET` to
the servers' `AXL_ADMIN_SECRET` instead.

**Token hashes move too.** The archive holds each token's SHA-256 hash (never the token
itself), so every machine keeps working once it points at the target. On each other
machine run `axl install --server URL --force` (or `axl login URL --force`): it first asks
the new server whether the machine's saved token works there, and if it does, it keeps the
token and only repoints, with no code and no browser approval. If the server does not
accept the token, it falls back to the usual login.

The saved token is only offered over a safe path: to an `https://` URL, to a loopback
`http://` address (`localhost`, `127.0.0.0/8` or `::1`), or over `http://` to the same host
and port the machine already used over `http://`. The URL is parsed once, the way the
request itself is made, so a URL that only looks local (`http://evil.example\@localhost`)
is treated as the host it really reaches; a URL with a user name or password is never sent
the token. Any other plain-`http` server gets the normal login instead, so the token never
crosses a new network path in clear text.

Subagent delegations that were still running arrive as `lost`, since their subagents
ran against the old server; their history is kept.

**What does not move:** pending one-time codes and device logins (create new ones), generic
deploy webhook secrets (rotate each hook on the new server), the delivery engine's GitHub cache and
health (rebuilt on its next pass), the admin secret, UI sessions and the GitHub token (set
them on the new server). `axl move` is a migration, not a backup: see
[back up and restore](deploy/backup.md).

| Flag | Meaning |
|---|---|
| `--from local\|URL` | Where the data is now. `local` is this machine's local server (`http://127.0.0.1:<port>`). |
| `--to URL\|local` | Where it goes. |
| `--yes` | Ask nothing: move, then point this machine at the target. Without a terminal it is required. |
| `--stop-source` | With `--from local`, stop the local service afterwards. `--yes` alone leaves it running. |
| `--no-browser` | Print the approval URL instead of opening it. |
| `--merge` | Merge into a target that already holds data (below). Without a terminal, add `--yes`. |
| `--dry-run` | With `--merge`: show what the merge would do and write nothing, on either server. Needs no `--yes`. |

### Merging into a server that has data

A target that already holds records is refused unless you merge:
`axl move … --merge`. In a terminal, `axl move` offers the merge itself when it finds the
target is not empty. Either way it first runs the merge as a **dry run** (the real import,
rolled back) and shows what it would do, then asks `Merge all of it into URL? [y/N]`.
`--merge --dry-run` stops after the preview; `--merge --yes` merges without asking.

```text
Merge preview, nothing was written:
  project github.com/acme/web → existing 0193…
  agent mac/claude-code in github.com/acme/web → existing 0193…
  token "mac" → existing 0193…
  agent mac/claude-code in github.com/acme/web target agent mac → macbook (alias from source): its sessions and claims move to 0193…
  agent mac/claude-code in github.com/acme/api split: the sessions of 1 of its 2 tokens → macbook (0193…), as their alias names this machine
  host alias mac: now leads to desktop (it led to macbook, which moved), for token 0193…
  setting user done.auto_ack_days: the source's newer value 7 replaces the target's 3
  the source's messages are numbered after the target's (seq + 12), its setting history too (seq + 3)
  new: 2 projects, 4 agents, 30 tasks, …
  already on the target: 1 projects, 1 agents, 97 usage_records, …
```

What a merge does:

- **The same thing on both sides is matched, not copied.** A project matches by its key
  (or a key the target knows as an alias, or the same local folder), a token by its hash, an
  agent by its project, host and harness, a usage record by its harness and request id. The
  target's row stays; every source record that pointed at the source's row now points at
  the target's. Everything else (tasks, events, messages, usage, delegations, reservations)
  is added with its own id.
- **Machine names follow renames on either side.** After [`axl host rename`](#machine-names)
  a server keeps the machine's old name as an alias, so a bridge still sending the old name
  is the renamed machine. After a merge every agent is named as its machine resolves it: an
  imported agent takes the target's new name for its machine; when the source renamed a
  machine the target also has, the target's agents and sessions under the old name move to
  the new one, as a rename on the target would; and an agent whose sessions come from two
  machines that now disagree on its name is split, each machine's sessions following its own
  name. Open tasks that asked for the old name ask for the new one once no agent is left
  under it. A machine's older names follow it too: after `mac → macbook` on one server and
  `macbook → desktop` on the other, a bridge still sending `mac` reaches `desktop`. The
  preview lists every such move and alias.
- **Messages and the settings history are renumbered** after the target's, in their own
  order. Each agent's read position moves with them; for an agent on both servers the one
  further on wins.
- **Settings: the newer value wins.** When both servers set the same setting, the value
  changed last stays, and the merge adds an entry to the setting's history saying what it
  replaced or kept. Per-project wake and delivery settings and the server switches are
  compared the same way (newest wins, no history).
- **Kept from the target:** a machine's name alias, a release record, and a PR link the
  target already tracks (the source's task arrives without that link).
- **All or nothing**, in one transaction, verified table by table like a plain move. A
  record that matches nothing but clashes with one on the target (the target already holds
  a copy of it, say from an earlier move of the same source) stops the whole merge.

An older target that cannot merge is refused before anything is sent; upgrade it first.

## Server and tokens

```sh
axl serve [--bind ADDR] [--trusted-header NAME] [--role web|worker|all]
axl token create --label NAME | list | revoke ID
axl token scopes ID | grant ID SCOPE | ungrant ID SCOPE
axl usage reprice [--since DATE] [--unpriced]
axl stats rebuild [--domain usage|task_flow|ci_episodes] [--since DATE]
```

`axl serve` runs the server in the foreground and needs `DATABASE_URL`; the flags override
`AXL_BIND`, `AXL_TRUSTED_HEADER` and `AXL_ROLE` (see [configuration](configuration.md)).
`--role` picks which parts run: `web` (the API, MCP, the UI and the event streams; `api` is
an alias), `worker` (the background work, with only the probes and metrics on `--bind`) or
`all` (both, the default). With `all`, `axl serve` is a small supervisor: it runs the
migrations once, then starts `axl serve --role web` on `--bind` and `axl serve --role worker`
on `AXL_WORKER_BIND` (a free loopback port by default), prefixes their log lines with
`[web]` and `[worker]`, restarts a child that fails (after 1 s, doubling to 30 s) and exits 1
when one fails 5 times within 5 minutes. SIGTERM or Ctrl-C stops both (a child still running
after 12 s is killed). `AXL_SUPERVISE=off` runs everything in one process instead; see
[Process roles](architecture.md#process-roles). `axl token`
also needs `DATABASE_URL`. It is the manual and admin path: `create` prints a token once
(redirect it into `~/.axl/token` with mode 0600), `list` shows id, label, creation, last use
and revocation (tab-separated when piped, a table on a terminal), and `revoke` cuts one off by id. For normal onboarding use `axl install` or
**Tokens → Connect a machine** instead. `axl migrate` has its own `--help`.

Tokens belong to the server, not to a scope. Each one carries a set of **granted scopes**:
the scopes its requests may name in `X-Axl-Scope` (see [`axl scope`](#axl-scope)). A new
token is granted the scope it was created in, and every token that existed before scopes is
granted `default`. `list` shows the tokens granted the server's scope. `scopes ID` prints the
token's granted scopes (id and name), `grant ID SCOPE` adds one (by name or id), and
`ungrant ID SCOPE` takes one away. A token's last scope cannot be taken: `ungrant` refuses
with `this is the token's last scope; revoke the token instead`, so a live token can always
act somewhere and stays listed. Today a server holds one scope, `default`; the commands
matter once it holds several.

`axl usage reprice` recomputes the stored cost of token usage records with the current price
table: the built-in one plus `AXL_PRICES_FILE` if set (see
[configuration](configuration.md#prices)). It also applies approved
[price packs](extensions.md#project-packs) for each record’s project. It needs `DATABASE_URL`. `--since` limits it to
records at or after a date (`YYYY-MM-DD`, UTC midnight, or an RFC 3339 timestamp);
`--unpriced` only touches records that have no price yet, so prices already stored stay as
they were. It prints `axl: repriced N records (M without a price)` to stderr, where M counts
the records whose model the table still does not know. Run it after changing the price table
or the prices file; the server does not need to stop.

`axl stats rebuild` recomputes the stats rollups (the hourly sums behind the usage page, the
autonomy API budget and the Metrics page's stage durations, and the CI failure episodes
behind its flake rate) from the raw records. It needs
`DATABASE_URL` and works on the database's own scope, like `axl usage reprice`. `--domain`
picks one rollup (`usage`, `task_flow` or `ci_episodes`; the default is every one). `--since` rebuilds only
the hours that received records at or after a date (`YYYY-MM-DD`, UTC midnight, or an RFC
3339 timestamp); for `task_flow`, the tasks updated since then and the hours their stage
spans end in; for `ci_episodes`, the pull request heads with a CI observation since then. Without it the whole rollup is rebuilt. It prints how many hours and rows it
wrote. The server keeps a rollup exact as it writes and reconciles it every 10 minutes, so
this is for repairs (say, after editing records by hand); it is safe while the server runs,
whose usage and task writes wait for it.

## Files on the client

| Path | Contents |
|---|---|
| `~/.axl/config.toml` | `server_url` and `port`, written by `login`, `install` and `service`; `host`, this machine's name, written by `login`, `install` and `axl host rename`; `current`, `scope` and `[servers.<name>]`, written by `axl server` and `axl scope`. |
| `~/.axl/token` | This machine's token for the `default` server, mode 0600. |
| `~/.axl/tokens/<name>` | This machine's token for the named server `<name>` (`axl server add`), mode 0600. |
| `~/.axl/projects.toml` | Repositories bound to a server and scope (`axl scope bind`). |
| `~/.axl/accounts/<harness>/<name>/` | A named [account](#axl-account)'s harness config dir (0700): its own login and sessions, plus links to the shared config. |
| `~/.axl/accounts.toml` | The default account per harness (`axl account default`) and `auto_switch` (`axl account auto-switch`). |
| `~/.axl/accounts/<harness>/.<name>.limits.json` | An account's last limit reading on this machine (0600), for `axl account list` and auto-switch. |
| `~/.axl/install-manifest.json` | What `axl install` changed, for `axl uninstall`. |
| `~/.axl/sessions/<pid>.json` | The bridge's session, for the hooks to find. `<pid>.seen` lists messages the hooks already surfaced; `<pid>.<session>.nudged` marks the one-time "working without an axle task" reminder as given, and `<pid>.<session>.leases` caches "holds a task" for 5 minutes. In a Claude Agent SDK host, `<pid>.rewake.json` records the asyncRewake gate, `<pid>.rewake.waiter` the newest waiter, `<pid>.rewake.wake` a wake handed to it, `<pid>.rewoken` the messages it woke the session for, and `<pid>.<session>.asked` the last pre-question deny. `<pid>.watch_cursor` is the newest mail an `axl watch` accounted for. `<bridge-pid>.resume.json` (named for the bridge's own pid) lives only for the moment a bridge [switches to a new `axl` in place](#the-bridge-switches-to-a-new-axl-in-place). The bridge removes them with the session file; each bridge also removes, at start, the `<pid>.*` files of harness processes that are no longer running (a harness killed before its bridge could clean up). Files of a live pid are never touched. |
| `<file>.axl-backup-<UTC timestamp>` | A copy of a harness file from before it was edited. |
| `~/.axl/logs/axl.log` | The local service's log. |

`AXL_SERVER_URL`, `AXL_TOKEN` and `AXL_HOST`, when set, win over the files.
