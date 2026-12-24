# Docker executor spike (Fleets 2b 1/2, axl-db0396ea)

Run on 2026-12-24 on MacMini (Docker server 29.8.2, linux/arm64 VM) with the owner's real
subscription logins, before any executor code. Six harness invocations, each a trivial
prompt. Secrets are never shown; logins are named by path only.

## Answers

| Question | Answer |
|---|---|
| 1. Read-only login mount? | **Yes for both**, but not "mount the whole folder": Claude Code runs with `~/.claude` read-only (warnings only); Codex fails with `~/.codex` read-only and works with only `auth.json` mounted read-only into a writable `CODEX_HOME`. |
| 2. Does SIGTERM stop it in time? | **Only with `--init`.** Codex as PID 1 ignores SIGTERM: `docker stop` took **10.35 s** and ended in SIGKILL (137). With `--init`: **0.27 s** idle, **0.68 s** mid tool call, "turn interrupted". Claude Code as PID 1 handles it: **0.47 s** (143), **1.29 s** mid tool call. |
| 3. Keychain login in a container? | **No**, confirmed: with no credentials file mounted Claude Code says `Not logged in · Please run /login`. `CLAUDE_CODE_OAUTH_TOKEN` in the env works; Codex's `~/.codex/auth.json` works. |

## Setup

Throwaway image (`axl-spike-db0396ea:throwaway`, removed afterwards):

```Dockerfile
FROM node:22-slim
# Codex is a Rust binary that needs the system CA bundle; node:22-slim has none (Node bundles its own).
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates
RUN npm i -g @anthropic-ai/claude-code @openai/codex && npm cache clean --force
```

Versions in the image: Claude Code 2.1.358, codex-cli 0.180.0. Every run used the plan's
locked-down flags, as the owner's uid, with a writable tmpfs home:

```sh
COMMON="--user 501:20 --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /home/u:uid=501,gid=20 -e HOME=/home/u -w /home/u"
```

Without `ca-certificates` Codex cannot reach OpenAI at all (`Connection failed: error
sending request`, five reconnects); Claude Code is unaffected. **The documented image must
install `ca-certificates`.**

## 1. Read-only login mount

### Claude Code: works (invocation 1)

```sh
docker run --rm $COMMON -v "$HOME/.claude:/home/u/.claude:ro" IMG \
  claude -p "Reply with exactly OK" --model haiku
```

Replied `OK`, exit 0, 5.1 s. Noise on stderr, nothing fatal:
- `Claude configuration file not found at: /home/u/.claude.json` (it suggests restoring from
  `~/.claude/backups/`). The home is writable, so it carries on.
- `couldn't save this session's transcript ... (read-only filesystem, EROFS)`. The
  message itself says to pass `--no-session-persistence`.

It authenticated from `~/.claude/.credentials.json` (see question 3).

**But the whole folder is too much to mount.** On this Mac, `~/.claude` also holds every
project transcript and `.credentials.json` holds **MCP OAuth tokens** for other services
(`mcpOAuth`: Slack, Linear, Atlassian, Sentry, and more) next to `claudeAiOauth`. A
container that gets the folder gets all of them.

### Codex: whole folder fails, the auth file alone works

```sh
docker run --rm $COMMON -v "$HOME/.codex:/home/u/.codex:ro" IMG \
  codex exec --skip-git-repo-check "Reply with exactly OK"
# Error: failed to initialize in-process app-server client: Read-only file system (os error 30)
```

Codex writes into `CODEX_HOME` at start-up (path aliases, app-server state, sessions), so a
read-only `~/.codex` is fatal. The host's `config.toml` (host MCP servers, hooks, model) is
wrong for a container anyway.

Mounting only the file under the home failed too, for a different reason: Docker creates the
parent `/home/u/.codex` as root to hold the bind mount, so uid 501 cannot write next to it
(`Permission denied (os error 13)`). What works (invocation 4): mount the file at a side path
and symlink it into a writable `CODEX_HOME`.

```sh
docker run --rm $COMMON -v "$HOME/.codex/auth.json:/mnt/login/codex/auth.json:ro" IMG \
  sh -c 'mkdir -p "$HOME/.codex" && ln -s /mnt/login/codex/auth.json "$HOME/.codex/auth.json" \
         && exec codex exec --skip-git-repo-check "Reply with exactly OK"'
```

Replied `OK`, exit 0, 2,444 tokens. It warned that bubblewrap is not on PATH; under
`--cap-drop ALL` Codex's own sandbox is not usable, and the container is the sandbox, so runs
use `--dangerously-bypass-approvals-and-sandbox` (invocation 6 did).

## 2. SIGTERM and the grace period

Idle runs (harness waiting on stdin, no tokens spent), timing `docker stop` with its default
10 s grace:

| Harness | `--init` | `docker stop` | Exit code |
|---|---|---|---|
| Codex (`codex exec -`) | no | **10.35 s** | 137 (SIGKILL) |
| Codex | yes | **0.27 s** | 143 |
| Claude Code (`claude -p`) | no | **0.47 s** | 143 |

Codex as PID 1 ignores SIGTERM: Linux drops signals to PID 1 that it has no handler for. The
Claude Code `--init` row is left out: it had already exited on its 3 s no-stdin timeout,
so it measured nothing.

Mid tool call, the way the daemon stops a run (SIGTERM to the foreground `docker run -i`
client, which forwards it to the container because sig-proxy is on by default without a TTY):

| Run | Container gone after | Result |
|---|---|---|
| Claude Code, no `--init`, running `sleep 60` via Bash (invocation 5) | **1.29 s** | client exit 143, no reply written |
| Codex, `--init`, running `sleep 60` (invocation 6) | **0.68 s** | `turn interrupted`, then exit |

**A SIGKILL to the client does not stop the container.** Codex without `--init`, idle:
10 s after SIGTERM to the client both the client and the container were still running. After
SIGKILL to the client the container did go, but only because its stdin closed and the idle
`codex exec -` exited on EOF. A busy harness does not read stdin, so it would keep running
with nothing attached, and `--rm` would not fire until it ended.

## 3. Keychain logins

```sh
docker run --rm $COMMON -v "$EMPTY_DIR:/home/u/.claude:ro" IMG \
  claude -p "Reply with exactly OK" --model haiku --no-session-persistence
# Not logged in · Please run /login   (exit 1, no tokens spent)
```

A Linux container cannot reach the macOS Keychain. On this Mac the login is in **both** the
Keychain item `Claude Code-credentials` and `~/.claude/.credentials.json` (written today;
the access token expires about 4 h later). Invocation 1 worked only because the file
existed. We don't know what keeps that file in step with the Keychain, and a Mac whose
login is only in the Keychain gives a container nothing.

What works instead:

- **Claude Code: `CLAUDE_CODE_OAUTH_TOKEN`** (invocation 5). No login folder was mounted; the
  token was in the env only. The run authenticated and reached its Bash tool. For the
  spike the value was the current access token, read from `.credentials.json` straight into
  the `docker run` process's env (`-e CLAUDE_CODE_OAUTH_TOKEN`, the name only, so the value
  was in no argv) and never printed. In real use the value comes from `claude setup-token`,
  a long-lived, inference-only token made for this purpose. It was not minted here, because
  that needs an interactive browser login.
- **Codex: `~/.codex/auth.json`** (ChatGPT login, `auth_mode: chatgpt`). Codex on macOS keeps
  it in a file, so no Keychain problem. Mounted read-only as shown above.

## What the Docker executor must do

**Mounts**
- Never mount a whole login folder. Mount one credential file read-only at a side path
  (`/mnt/login/<harness>/...`). axl builds a writable home in the container (tmpfs) and
  links the file in. axl passes the paths and never opens the files.
- Run Claude Code with `--no-session-persistence`, or give it a writable `~/.claude` in the
  tmpfs home, so a run doesn't log EROFS errors.
- Never put a bind mount under a path the container user has to write to. Docker creates
  the parent directories as root.

**Auth handoff (recommended)**
- **Claude Code:** the owner runs `claude setup-token` once per account and saves the token in
  a 0600 file, e.g. `~/.axl/logins/<account>/claude-oauth-token`. `[docker.login]` names that
  file; it is mounted read-only, and the container entrypoint exports it as
  `CLAUDE_CODE_OAUTH_TOKEN` before it execs the harness. Not `docker run -e NAME=value`:
  Docker stores the values of env vars passed with `-e` in the container config, and
  `docker inspect` shows them. This was not re-checked in the spike. The token is also
  never refreshed, so it can't rotate the owner's login (see risks). On Linux nodes the
  `~/.claude/.credentials.json` file works as well, with the same refresh risk as Codex.
- **Codex:** mount `~/.codex/auth.json` read-only and symlink it into a tmpfs `CODEX_HOME`
  with a minimal container `config.toml`. Run with
  `--dangerously-bypass-approvals-and-sandbox`, since the container is the sandbox.
- The image needs `ca-certificates`.

**Stop and grace**
- Always pass `--init` (tini as PID 1). Without it Codex ignores SIGTERM and every cancel
  costs the full grace and a SIGKILL.
- Name the container `axl-run-<run>` and label it (`axl.run=<run>`). Store the name in the
  journal.
- Cancel and lost-run path: SIGTERM to the `docker run` client's group (it forwards the
  signal; both harnesses exit in under 1.5 s). If the container still exists after
  `KILL_GRACE` (10 s, the same as Docker's default), run `docker rm -f axl-run-<run>`.
  Killing the client alone can leave the container running.
- The start-up sweep after a crash removes containers labelled `axl.run` that have a journal
  entry (`docker ps -a --filter label=axl.run`), then runs `destroy`.
- Keep `-i` and no `-t`, so the claim still goes in on stdin and signals are forwarded.

## Risks

- **A token refresh in the container can sign the owner out.** Both logins are OAuth with
  rotating refresh tokens. If a run outlives the access token (Claude Code: hours; Codex:
  this one had 35 h left, and Codex refreshes about every 8 days), the harness refreshes it
  inside the container. It cannot write the new pair back to the read-only file, and the
  host's stored refresh token may now be spent, which would sign the owner out on the host.
  Neither run here refreshed (the host files' mtimes are unchanged). `setup-token` avoids
  this for Claude Code. For Codex, options: an API key, refresh on the host before each run
  (`codex login status`, unverified), or accept the risk and document it.
- **The macOS `.credentials.json` is not guaranteed.** Don't build on it; use `setup-token`.
- **Read-only Codex depends on Codex never replacing `auth.json` in place.** If it ever
  refreshes, it writes through the symlink (EROFS) or replaces the link in the tmpfs. Either
  way the host file is untouched, but the run may fail at that point.

## Cleanup

Every container was started with `--rm` or removed (`docker ps -a --filter name=axl-spike`
is empty), and the throwaway image was deleted. No harness config was changed: logins were
only mounted read-only, so nothing needed a backup. `~/.codex/auth.json` and
`~/.claude/.credentials.json` kept their mtimes (2026-12-15 22:31 and 2026-12-24 07:19).
