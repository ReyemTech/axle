# Fleets phase 2: run queue and self-hosted node daemon, implementation plan

**Spec:** [`../specs/2026-12-11-fleets-design.md`](../specs/2026-12-11-fleets-design.md),
sections 2 (node daemon), 3 (lifecycle), 4 (scheduler), 5 (run token), 7 (GitHub access),
8 (isolation), 11 (UI), the data model, protocols, failure handling, security model, rollout
item 2 and "For the builder". **Phase 1:**
[`2026-12-20-fleets-1-client-server-split.md`](2026-12-20-fleets-1-client-server-split.md),
shipped in v0.3.0. **Task:** axl-ce9e4083.

**Goal:** the human presses **Run on fleet** on a task; an enrolled machine running
`axl node run` claims the run, clones the repository, starts Claude Code or Codex headless
with the machine's own login (`local` credentials), the harness works the task through the
normal Axle flow (claim, worktree, PR, `task_complete`), and the run reports how it ended.
Failures a human must act on show as Needs you cards.

**In scope (rollout item 2):** the `fleet` store area and migrations; node enrollment;
`/v1/fleet/*` (stream, heartbeat, claim, phase, log, finish, git-token); the scheduler job;
task reservation; run tokens with expiry; `axl node` and its service unit; per-run GitHub App
tokens and the credential helper; `local` credentials only; the Fleet page, **Run on fleet**,
the run page, Needs you cards. Claude Code and Codex only.

**Also in scope (owner decision 2026-12-21, Q3):** automatic follow-up runs and the
pending-trigger machinery (`run_pending_triggers`), moved here from phase 5: a review, CI or
merge-queue follow-up on a task an ended run holds dispatches a fleet run by itself, within
the node's tier and concurrency limits. There is no **Run follow-up** card or button.

**Out of scope (later phases):** the vault, API keys, subscription tokens, `/secrets`,
`PUT …/credential`, login relay (phase 3); `run_context` and transcript excerpts (phase 4);
automatic dispatch of new work, `FleetPolicy`, `fleet_run_usage`, `RunFinished` (phase 5);
hosted pools, placement, the k8s executor (phase 6); OpenCode, Gemini CLI and Copilot CLI.

## 0. What the tree looks like now (2026-12-21, `origin/main` at 48170dffb)

The spec was written against the 2026-12-11 tree. These changed what phase 2 builds:

| Spec assumption | Tree today | Effect on this plan |
|---|---|---|
| A `client` feature | Phase 1 shipped one feature, `server` (default on); the client half is what compiles without it (phase 1 D1). | Node daemon code is always compiled and never imports a `cfg(server)` module; wire types live in `src/shared/fleet.rs`. CI's `thin` job (`cargo check -p axl`) enforces it. |
| `ServerBuilder`, jobs and `LeaderLease` not on `main`; scheduler "a plain loop until #273" | `src/embed/` has `JobSpec` (`every`, `.on_workers()`, `.per_scope()`); `Placement::OncePerCluster` exists but `build()` refuses it; `service::leader` runs leader tasks. | The scheduler is a built-in `JobSpec::every(…).on_workers().per_scope()` in `src/embed/builtin.rs`, like `lifecycle-stalls`: guarded writes, safe on several workers. |
| No cross-replica event relay | `src/events.rs` relays every replica's outbox rows on Postgres (`LISTEN/NOTIFY`). | Fleet hints (`run_queued`, `run_cancel`, `node_drain`) reach a node on any replica; the 30 s poll stays as the safety net. |
| `runners` table unused name | `migrations/*/0010_wake_up.sql` created `runners` and `wake_attempts.run_id` (old headless-wake design, unused by code but exported by the archive). | All new names carry the `fleet_` prefix; nothing reuses `runners`. |
| The harness reads `AXL_TOKEN`/`AXL_HOST`/`AXL_PROJECT` | Bridge (`src/bridge/mod.rs` `Config::resolve`) honours `AXL_TOKEN`, `AXL_HOST`, `AXL_SERVER_URL`; `AXL_PROJECT` in `bridge/project.rs`; hooks reach the server through `client::config` (`AXL_SERVER_URL`). | The run env is `AXL_SERVER_URL`, `AXL_TOKEN`, `AXL_HOST`, `AXL_FLEET_RUN`, `AXL_FLEET_EPOCH`. The project comes from the clone's `origin`, so `AXL_PROJECT` is not needed. |
| `codex exec` behaves like a session | `src/session_mode.rs`: a one-shot Codex run (`codex exec`) is detected from the Codex ancestor's argv; the bridge enrols only on first call and **every hook is silent**. Codex hands MCP servers "only a short list of environment variables". | A fleet run must override one-shot detection (`AXL_FLEET_RUN`, or the `axl-fleet` profile in the Codex argv), and the Codex MCP entry must name the env vars it forwards (`env_vars`). See 9.4. |
| GitHub tokens cached per installation | `delivery/github/app.rs` `AppClient::mint` posts no body; `TokenCache::get_or_mint` keys on installation id; no revoke call exists. | New `mint_for_run` (narrowed body), `revoke_installation_token`, and sealed per-run rows; the shared cache is not used for runs. |
| Tokens pruned after 7 days | `sessions.token_id` references `tokens`; a run's session keeps referencing its run token. | Run tokens are revoked, never deleted (D9). |
| A second token kind only for nodes | `tokens` has no `kind`; `check_token` / `check_token_scopes` take no `now`. | Add `kind` and `expires_at`, and a `now` parameter to both checks. |

## 1. The spike (first step, before PR 2)

PR 1 (server half) does not depend on harness behaviour and starts in parallel. The spike
settles every **assumed** cell of the harness table and must finish before PR 2's executor is
written. Its results amend section 9.3 of this plan (a `docs:` commit) and set
`shared::fleet::MIN_VERSIONS` to the versions it ran.

### 1.1 Already verified while writing this plan (no tokens spent)

Claude Code 2.1.351, codex-cli 0.179.0 on macOS:

- `claude -p` runs hooks: `--bare` is documented as the mode that skips hooks (from settings
  and installed plugins), keychain reads and CLAUDE.md discovery. So plain `-p` keeps them.
- Claude flags: `-p`, `--output-format stream-json`, `--mcp-config`, `--strict-mcp-config`,
  `--permission-mode {acceptEdits,auto,bypassPermissions,manual,dontAsk,plan}`,
  `--permission-prompts none` ("anything that would prompt is denied automatically"),
  `--allowedTools`, `--add-dir`, `--settings <file-or-json>`, `--append-system-prompt`,
  `-n/--name`, `--max-budget-usd`, `--dangerously-skip-permissions`.
- Codex flags: `codex exec --json`, `-C`, `--add-dir`, `-s workspace-write`,
  `-p/--profile` ("layer `$CODEX_HOME/<name>.config.toml` on top of the base user config"),
  `-o/--output-last-message <file>`, `--ignore-user-config` ("auth still uses
  `CODEX_HOME`"), `--dangerously-bypass-approvals-and-sandbox`,
  `--dangerously-bypass-hook-trust`, `--ephemeral`.
- **Auth probes and config-dir isolation:**
  - `claude auth status --json` exits **0** when logged in, **1** when not; its JSON has
    `loggedIn`, `authMethod`, `loginExpiresAt`, `configDirectory`, `subscriptionType`.
  - With `CLAUDE_CONFIG_DIR=<empty dir>` it reports `{"loggedIn":false,"authMethod":"none"}`:
    a per-run config dir does **not** see the machine's keychain login.
  - `codex login status` exits **0** logged in; with `CODEX_HOME=<empty dir>` it exits **1**.
  - Conclusion: `CLAUDE_CONFIG_DIR` and `CODEX_HOME` isolate auth fully, which is exactly
    why `local` runs cannot use them. Phase 2 runs with the user's global config (spec
    section 3, "Exception, `local` credentials"); isolation arrives with vault credentials
    in phase 3.

### 1.2 Spike command list (in order; record every exit code and the last 20 lines)

Steps S1–S3 spend no model tokens. S4 onwards spend a few. Use a throwaway GitHub repository
the App covers (for example `ReyemTech/axl-fleet-spike`), never a real project.

```sh
# S1 versions (become MIN_VERSIONS)
claude --version; codex --version

# S2 login probes (already verified above; re-run on the Linux node too)
claude auth status --json >/dev/null; echo $?
CLAUDE_CONFIG_DIR=$(mktemp -d) claude auth status --json >/dev/null; echo $?
codex login status >/dev/null; echo $?
CODEX_HOME=$(mktemp -d) codex login status >/dev/null; echo $?

# S3 the exact auth-failure output per harness (unauthenticated, so free)
CLAUDE_CONFIG_DIR=$(mktemp -d) claude -p "say ok" --output-format stream-json --verbose > s3-claude-out.jsonl 2> s3-claude-err.txt; echo $?
ANTHROPIC_API_KEY=sk-ant-invalid claude -p "say ok" --bare --output-format stream-json --verbose > s3-claude-key.jsonl 2>&1; echo $?
h=$(mktemp -d); CODEX_HOME=$h codex exec --json --skip-git-repo-check "say ok" > s3-codex-out.jsonl 2> s3-codex-err.txt; echo $?
echo sk-invalid | CODEX_HOME=$h codex login --with-api-key && CODEX_HOME=$h codex exec --json --skip-git-repo-check "say ok" > s3-codex-key.jsonl 2>&1; echo $?

# S4 a scratch server and a run-like environment
d=$(mktemp -d); export DATABASE_URL=sqlite://$d/axl.db
cargo run -- serve --bind 127.0.0.1:7499 &   # wait for /readyz
tok=$(cargo run -q -- token create --label spike)
git clone https://github.com/ReyemTech/axl-fleet-spike $d/clone
cat > $d/mcp.json <<EOF
{"mcpServers":{"axle":{"command":"$(command -v axl)","args":["bridge","--harness","claude-code"]}}}
EOF
export AXL_SERVER_URL=http://127.0.0.1:7499 AXL_TOKEN=$tok AXL_HOST=spike.f1 AXL_FLEET_RUN=spike AXL_FLEET_EPOCH=1

# S5 Claude headless, run-style flags
cd $d/clone && claude -p "Call the axle whoami tool, print the agent label it returns, then stop." \
  --output-format stream-json --verbose --mcp-config $d/mcp.json --strict-mcp-config \
  --permission-mode auto --permission-prompts none --add-dir $d -n run-spike > $d/s5.jsonl; echo $?
# check: (a) label is spike.f1 (MCP child got the env); (b) the init event's mcp_servers lists
# exactly one axle server (the plugin's is suppressed); (c) a session row exists with the hook
# having registered it (sqlite3 $d/axl.db 'select count(*) from sessions'); (d) last line has
# "type":"result"; (e) auto mode accepted headless. Repeat without --verbose (is it required?)
# and with --permission-mode acceptEdits --allowedTools "Bash(git:*) Bash(gh:*) Bash(axl:*)".
# (f) Q4: repeat with `--settings <cfg>/settings.json` holding the sandbox block of 9.3 and
# check the sandbox applies under `claude -p`: a write outside allowWrite and a fetch to a
# domain outside allowedDomains are denied, not prompted (failIfUnavailable makes a missing
# sandbox an error, not a silent pass).

# S6 push path with the credential helper and the gh shim (Claude)
mkdir $d/bin; printf '#!/bin/sh\necho "$@" >> %s/gh.log\nexec %s "$@"\n' $d "$(command -v gh)" > $d/bin/gh; chmod +x $d/bin/gh
PATH=$d/bin:$PATH GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=credential.helper GIT_CONFIG_VALUE_0= \
  GIT_CONFIG_KEY_1=credential.https://github.com.helper GIT_CONFIG_VALUE_1="!$d/helper.sh" \
  claude -p "Create branch spike-$RANDOM, add a file, commit, push, open a draft PR with gh, then stop." \
  --output-format stream-json --verbose --mcp-config $d/mcp.json --strict-mcp-config \
  --permission-mode auto --permission-prompts none --add-dir $d > $d/s6.jsonl; echo $?
# helper.sh logs its call and prints a token from `axl github token` for the spike repo.
# check: gh.log non-empty (gh found through PATH), helper log non-empty, PR exists, commit author.

# S7 Codex headless with the axl-fleet profile (back up ~/.codex first)
cp -p ~/.codex/config.toml ~/.codex/config.toml.spike-bak
cat > ~/.codex/axl-fleet.config.toml <<'EOF'
[mcp_servers.axle]
env_vars = ["AXL_SERVER_URL", "AXL_TOKEN", "AXL_HOST", "AXL_FLEET_RUN", "AXL_FLEET_EPOCH"]
[sandbox_workspace_write]
network_access = true
EOF
cd $d/clone && codex exec --json -C $d/clone --add-dir $d -s workspace-write -p axl-fleet \
  -o $d/last.txt "Call the axle whoami tool, print the agent label, run git ls-remote origin, then stop." > $d/s7.jsonl; echo $?
# check: (a) label spike.f1 (profile merged env_vars into the base [mcp_servers.axle]);
# (b) a hook registered or heartbeated the session (hooks run with AXL_FLEET_RUN or not);
# (c) git ls-remote worked inside the sandbox; (d) last.txt holds the final message.
# Fallback if (a) fails: -c 'mcp_servers.axle.env_vars=["AXL_SERVER_URL",...]' instead of -p.

# S8 Codex push path: S6's prompt and env with S7's command line.

# S9 process-group kill: start S5 under `setsid`, kill -TERM -<pgid> after 5 s, then
pgrep -x claude; pgrep -x codex; pgrep -fl "axl bridge"   # must be empty

# S10 usage: after S5 and S7
sqlite3 $d/axl.db 'select harness, count(*) from usage_records join sessions on sessions.id = usage_records.session_id group by 1'
# zero rows for a harness: the executor must flush usage itself (9.6).
```

### 1.3 What the spike decides

| Question | Decided by | Default if the spike disagrees |
|---|---|---|
| Auth-error patterns per harness | S3 output becomes `shared::fleet::AUTH_PATTERNS` (substring list per harness), tested against the recorded fixtures in `tests/fixtures/fleet/`. | The re-probe rule alone (9.5). |
| `--verbose` required with `-p --output-format stream-json` | S5 | Always pass it. |
| Plugin MCP suppressed by `--strict-mcp-config` | S5 (b) | If not: pass `--settings '{"enabledPlugins":{"axle@…":false}}'` for the run. |
| Hooks fire under `claude -p` | S5 (c) | Fall back to the executor's usage flush and heartbeat-free run. |
| Claude `sandboxed` profile (Q4) | S5 (e), (f) | None: the sandbox must apply under `claude -p` (`failIfUnavailable`); if it does not, Claude Code is offered only with `full` until it does. |
| Codex profile merge and `env_vars` | S7 (a) | `-c 'mcp_servers.axle.env_vars=[…]'`. |
| Codex hooks see the run env | S7 (b) | Hooks detect the run from the Codex argv (`-p axl-fleet`). |
| Network in the Codex sandbox | S7 (c) | `full` profile is the only working one; Codex is offered only with `full` and the Fleet page says so. |
| `gh` resolved through `PATH` | S6/S8 | Also export `GH_TOKEN` at spawn (token refresh then needs the shim anyway, so the plan fails loudly in the run log). |
| Usage collected by hooks | S10 | Executor flush (9.6). |

### 1.4 Spike results (2026-12-23, macOS, Claude Code 2.1.351, codex-cli 0.179.0)

Run against a scratch `axl serve` (0.3.4, SQLite, `127.0.0.1:7499`) with a scratch token. Two
deviations from 1.2: no GitHub spike repository (the clone's `origin` was a local bare repo, so
`gh pr create` and the credential helper were not exercised), and S7's network check was
`git ls-remote https://github.com/ReyemTech/axle HEAD`. Harnesses ran in a daemon-like
environment (`env -i` plus the run env) and, after the first S5 run, detached from the
coordinating session's process tree (reparented to launchd), as under `axl node`.

| Step | Result | Evidence |
|---|---|---|
| S1 | pass | `2.1.351 (Claude Code)`, `codex-cli 0.179.0`. |
| S2 | pass | Logged in: both probes exit 0. Empty `CLAUDE_CONFIG_DIR` / `CODEX_HOME`: exit 1. |
| S3 | pass | Exact failure output recorded in `tests/fixtures/fleet/` (below). All four exit 1. |
| S4 | pass | Scratch server ready in 1 s, token created, local origin cloned. |
| S5 | pass, two corrections | Agent `…/spike.f1/claude-code`, one `axle` MCP server (`source: dynamic`), sessions on the scratch server, `permissionMode: auto`. **The last line is not the result**: a plugin's `{"type":"system","subtype":"ui_status"}` follows it. Without `--verbose`: exit 1, `--output-format=stream-json requires --verbose`. `acceptEdits` + `--allowedTools "Bash(git:*) …"`: `whoami` was denied, so MCP tools need `mcp__axle__*` in the allow list. |
| S5 (f) | pass | With the 9.3 `settings.json`: a write outside `allowWrite` failed (`Operation not permitted`), `curl https://example.com` failed (`CONNECT tunnel failed, response 403`), and a write in the run dir and `git ls-remote https://github.com/…` worked. Nothing prompted. The sandbox blocks SSH, cloud and GnuPG credential reads by default, so a clone must use HTTPS. |
| S6 | partial | The push to origin worked, with the machine's git identity and no trailer. The gh shim was found through `PATH`: the model's `gh --version` and the PostToolUse hook's `gh pr view` both reached it. Credential helper: **not verified, needs a GitHub repo**. |
| S7 | pass (a, c, d); (b) not observable | `-p axl-fleet` merges `env_vars` into the base `[mcp_servers.axle]` (also visible without tokens: `codex -p axl-fleet mcp get axle --json`). `whoami` returned `…/spike.f1/codex` from the scratch server. `git ls-remote` exited 0 in `workspace-write` with `network_access = true`. `last.txt` held the final message. No hook reached the server (one-shot `codex exec`; nothing reads `AXL_FLEET_RUN` yet). |
| S8 | fail for `sandboxed` | `workspace-write` keeps `<-C dir>/.git` read-only: `git switch -c` was denied by the sandbox. The user's `approval_policy = "on-request"` with `approvals_reviewer = "auto_review"` escalated it, and the command then ran **outside** the sandbox. `gh` was **not** found through `PATH`: Codex runs `/bin/zsh -lc`, and the login shell's profile put `/opt/homebrew/bin` before the shim. A token-free check (`codex sandbox -P :workspace`) showed that a clone's `.git` is writable when the writable root is the clone's parent. |
| S9 | pass | `setsid` (via perl; macOS has no `setsid` binary), then `kill -TERM -<pgid>` mid-run: claude and its `axl bridge` were in the group, and nothing survived. |
| S10 | Claude yes, Codex no | `usage_records`: 13 for `claude-code`, 0 for `codex`. |

Spend: Claude `total_cost_usd` about $1.16 in total over S5, S5 repeats and S6 (notional on a Max
subscription; the killed S9 run is not counted). Codex: S7 103k input (76k cached) and 290 output tokens; S8 150k
input (117k cached) and 697 output tokens.

**Decisions (the 1.3 rows):**

| Question | Decided |
|---|---|
| Auth-error patterns | From the fixtures. Claude: the assistant event's `"error":"authentication_failed"`, and the result texts `Not logged in · Please run /login` and `Invalid API key · Fix external API key` (`is_error: true`, exit 1). Codex: ``Not logged in. Run `codex login` `` (stderr), `auth error: 401`, `invalid_api_key`, and a final `{"type":"turn.failed"}`. Never a bare `401 Unauthorized` or `authentication required`: the axl hook prints `axle server answered 401 Unauthorized` into Claude's stream, and Codex logs other MCP servers' `authentication required` on stderr. |
| `--verbose` | Required (verified). |
| Plugin MCP under `--strict-mcp-config` | Suppressed (verified). The plugin's hooks still run. |
| Hooks under `claude -p` | Fire (verified: the Stop hook reported the turn, and hooks posted usage). |
| Claude `sandboxed` (Q4) | Applies under `claude -p` (verified). Ship the profile. |
| Codex profile merge and `env_vars` | Works (verified). Keep `-p axl-fleet`. |
| Codex hooks see the run env | Not observable yet. Default: hooks detect the run from the Codex argv (`-p axl-fleet`), with `AXL_FLEET_RUN` as a second signal. |
| Network in the Codex sandbox | Works (verified). New blocker: `.git` is read-only and escalations run unsandboxed (S8). Default until a follow-up spike passes: Codex is offered only with `full`, and the Fleet page says so. Candidate fix to spike: `approval_policy = "never"` in the profile, plus `-C <run dir>` with the clone a subdirectory. |
| `gh` through `PATH` | Claude: yes. Codex: no. Default: export `GH_TOKEN` at spawn for every run, and keep the shim for Claude and for token refresh. Not tested: Codex `allow_login_shell = false`. |
| Usage by hooks | Claude: yes. Codex: no. The executor flushes Codex usage (9.6). |

**`shared::fleet::MIN_VERSIONS` (intended):** `claude-code` 2.1.351, `codex` 0.179.0, the versions
this spike ran. This replaces 9.3's 2.1.259 floor.

**Other findings for PR 2:**

- `axl hook` from a binary newer than the install manifest's `installed_by` runs `install
  --refresh` in process and rewrites every harness config on the machine to point at itself
  (the spike hit this once with a worktree build and restored the configs from the `.axl-backup`
  copies). The executor and the run's `mcp.json` must use the installed `axl`, the same one
  that wrote the manifest, never a second binary.
- A SessionStart hook resolves its session by process ancestry. In the one run started inside
  an interactive session, it found that session's bridge file, because the run's own bridge had
  not started yet. It then posted to that session's server with the run token, which answered
  401. Under `axl node` no ancestor has a session file. Even so, a hook that sees
  `AXL_FLEET_RUN` must take the server from `AXL_SERVER_URL` and never fall back to an
  ancestor's file.
- Both harnesses need stdin closed (`/dev/null`). Claude `-p` otherwise waits 3 s and warns.
  `codex exec` prints `Reading additional input from stdin`.
- Codex loads the user's whole config: every other `[mcp_servers.*]` starts too, along with
  their errors on stderr, and `~/.codex/hooks.json` loads beside `config.toml`.

## 2. Data model and migrations

**One migration pair**, all additive, in PR 1: `migrations/{sqlite,postgres}/<YYYYMMDDHHMM>_fleet.sql`
(UTC stamp when written; re-stamp if a parallel migration it depends on lands later). No
contract or rebuild step, so an older axl still starts on the migrated database.

### 2.1 Server-level tables (no `scope_id`)

```sql
ALTER TABLE tokens ADD COLUMN kind TEXT NOT NULL DEFAULT 'agent'
    CHECK (kind IN ('agent', 'node', 'run'));            -- postgres: text
ALTER TABLE tokens ADD COLUMN expires_at TEXT;           -- postgres: timestamptz
```

`enrollments` is scoped already (`202612041835_scope_columns.sql`):

```sql
ALTER TABLE enrollments ADD COLUMN purpose TEXT NOT NULL DEFAULT 'agent'
    CHECK (purpose IN ('agent', 'node'));
```

### 2.2 Scoped tables

All four follow `202612192004_standing_jobs.sql`: SQLite `scope_id TEXT NOT NULL DEFAULT ''`
plus `<t>_scope_required` / `<t>_scope_fixed` triggers; Postgres `scope_id uuid NOT NULL
DEFAULT axl_current_scope()`, `PRIMARY KEY (scope_id, id)`, `ENABLE` + `FORCE ROW LEVEL
SECURITY`, policy `axl_scope`, every index leading with `scope_id`, composite foreign keys
(`ON DELETE SET NULL (col)` where nullable). New tables need no FORCE lift: they reference
existing parents but nothing existing references them.

```
fleet_nodes
  id, scope_id, name, token_id → tokens(id), status ('active'|'draining'|'removed'),
  capacity int, labels json, harnesses json  -- [{name, version, login: ok|needs_login}]
  permission_profile json, os, arch, version, last_heartbeat_at, created_at, removed_at
  UNIQUE (scope_id, name) WHERE status <> 'removed'

fleet_runs
  id, scope_id, task_id → tasks, project_id → projects, node_id → fleet_nodes NULL,
  node_name text NULL,           -- kept for history (archives drop node_id)
  slot int NULL, session_id → sessions NULL, harness text,
  purpose ('plan'|'work'|'followup'), status ('queued'|'claimed'|'preparing'|'running'
  |'finished'|'failed'|'lost'|'cancelled'|'timed_out'),
  outcome NULL ('completed'|'plan_submitted'|'blocked'|'released'|'no_progress'),
  attempt int DEFAULT 1, retry_of → fleet_runs NULL, requested_by text, reason ('manual'),
  lease_expires_at, lease_epoch int DEFAULT 0, queued_at, claimed_at, started_at, ended_at,
  exit_code, branch, head_sha, summary, error, run_token_id → tokens(id) NULL,
  log_bytes int DEFAULT 0
  UNIQUE (scope_id, task_id) WHERE status IN ('queued','claimed','preparing','running')
  UNIQUE (scope_id, node_id, slot) WHERE status IN ('claimed','preparing','running')
  INDEX (scope_id, status, queued_at) WHERE status = 'queued'
  INDEX (scope_id, lease_expires_at) WHERE status IN ('claimed','preparing','running')
  INDEX (run_token_id) WHERE run_token_id IS NOT NULL   -- session bind (2.4)

fleet_run_events          append-only
  id, scope_id, run_id → fleet_runs, at, kind, detail json
  INDEX (scope_id, run_id, at)

fleet_run_logs            capped per run, pruned by age
  scope_id, run_id → fleet_runs, seq int, at, stream ('stdout'|'stderr'|'node'), text
  PRIMARY KEY (scope_id, run_id, seq)

fleet_run_github_tokens   sealed per-run installation tokens
  id, scope_id, run_id → fleet_runs, sealed blob, key_id, expires_at, revoked_at NULL
  INDEX (scope_id, run_id) ; INDEX (scope_id, expires_at) WHERE revoked_at IS NULL
```

Left out until their phase (added later as additive migrations): `placement`,
`require_labels`, `credential_id`, `trigger`, `fleet_credentials`, bindings,
`fleet_run_usage`, `run_pending_triggers`. `reason`, `purpose`, `status` and `outcome` are
plain text with no `CHECK` (the value lists above are documentation), as
`wake_attempts.outcome` is, so later phases add values (`reason = autonomy` in phase 5)
without a SQLite rebuild.

### 2.3 Catalogue chores (PR 1)

- `src/store/scopes.rs`: `PURGE_ORDER` (91 → 96): `fleet_run_logs`, `fleet_run_events`,
  `fleet_run_github_tokens` in "No scoped table references these"; `fleet_runs` then
  `fleet_nodes` in "Referenced only by the tables above". `PURGE_SELF_REFS` gains
  `("fleet_runs", &["retry_of"])`. A purge already revokes tokens left with no grant, so a
  purged scope's node and run tokens die with it.
- `src/store/archive.rs` `TABLES`: all five fleet tables **skipped** with reasons (as built
  in PR 1: runs are tied to the source server's nodes and run tokens, so exporting their
  history is left for a follow-up). The `tokens` export gains `kind` and `expires_at`.
- Project folds need nothing: fleet runs exist only for GitHub projects, and only local
  projects fold.
- These are enforced by existing tests: `store_scope`, `pg_rls`
  (`catalogue_rls_forced`, `catalogue_fks_are_composite`, `purge_order_matches_catalogue`,
  `every_scoped_table_has_scope_index`), `migrations`, `store_archive`, and
  `sqlite_scope_lint` (every scoped table query names `scope_id = ?1`).

### 2.4 Session bind without a header

The bridge mints a random session id; the session is created by `Store::create_session` with
the presenting token. **The run's session is the first session created with its run token.**
`create_session` (both backends) gains one statement in its transaction:

```sql
UPDATE fleet_runs SET session_id = ?session, status = 'running', started_at = ?now
 WHERE scope_id = ?1 AND run_token_id = ?token AND session_id IS NULL
   AND status IN ('claimed', 'preparing');
```

and records a `session_bound` run event when it matched. No new header, no identity argument.
The session bind is the **only** transition to `running`: the phase endpoint accepts `preparing`
alone, so a run can never be `running` without its session bound, and settlement and follow-up
ownership checks always find `session_id`.

## 3. Tokens and enrollment

- **Kinds.** `store::TokenKind { Agent, Node, Run }` in `src/store/auth.rs`.
  `check_token(hash, now)` and `check_token_scopes(hash, now)` gain `now` and the condition
  `AND (expires_at IS NULL OR expires_at > ?now)`; `check_token_scopes` also returns the
  kind. `AuthService::verify_scoped` passes `clock.now()` (it already has it).
- **Route enforcement** in `http::require_token`: it inserts `AuthKind(kind)` beside
  `AuthToken`. A `node` token is refused (403 `wrong_token_kind`) everywhere except the node
  routes; an `agent` token is refused on node and run routes; a `run` token acts as an agent
  (`/mcp`, `/v1/*` agent routes) plus `/v1/fleet/runs/{its run}/*`. The `/mcp` layer gets the
  same check. One function, `fleet::admit(kind, path)`, unit-tested.
- **Listings.** `list_tokens`, `listed_token_scopes` and `host_uses` keep `kind = 'agent'`
  only, so the Tokens page, `axl token list`, the Machines page and the host-clash check
  (`HostService::check`) never see node or run tokens. Node and run tokens show on the Fleet
  page.
- **Enrollment.** `NewEnrollment` gains `purpose`; `/ui/connect` issues a code with
  `purpose: node` from a new **Node** choice. `consume_code` and `poll_device` (both
  backends): for a `node` enrollment, in the same transaction, the token is inserted with
  `kind = 'node'` and a `fleet_nodes` row is inserted (`name` = the sanitized host,
  `capacity` 1, `status` active). The reply carries `node_id`. A tenant node is granted
  exactly the enrollment's scope; nothing grants a node token a second scope in phase 2.
- **Run tokens** are minted by the claim (5.2): `auth::mint()` in the service, the hash
  inserted by the guarded claim transaction with `kind = 'run'`, `expires_at = now +
  max_runtime + 15 min`, and one `token_grants` row for the scope. Settle and every ended
  state set `revoked_at`. They are never deleted (D9).

## 4. Protocols (`/v1/fleet/*`)

New `src/http/fleet.rs`, merged into the `/v1` nest behind `require_token`. Request and
reply types are `serde` structs in **`src/shared/fleet.rs`** (always compiled), so the node
and the server share them. Every write from a run carries `X-Axl-Run-Epoch`; a mismatch or
an ended run is **409 `run_lost`** and the node kills the run.

| Method and path | Token | Body → reply |
|---|---|---|
| `POST /v1/enroll` (existing) | none (code) | `{code, host}` → `{token, node_id?}`; a node code mints a node token. |
| `GET /v1/fleet/stream` | node | SSE, keep-alive 15 s: `run_queued {run}`, `run_cancel {run}`, `node_drain {drain}`. Hints only; no replay. |
| `POST /v1/fleet/heartbeat` | node | `{harnesses:[{name,version,login}], capacity, free, labels, active:[{run,epoch,phase}], version, os, arch, permission_profile, drain?}` → `{drain, cancel:[run], keep_workdir_hours, log_cap_bytes}`. Renews the listed runs' leases (guarded on node and epoch). |
| `POST /v1/fleet/claim` | node | `{free, harnesses}` → 200 `ClaimedRun` or 204. |
| `POST /v1/fleet/runs/{id}/phase` | run | `{phase: preparing, detail}` → 204 (`running` is set only by the session bind, 2.4). |
| `POST /v1/fleet/runs/{id}/log` | run | `{chunks:[{seq, stream, text}]}` (≤ 64 KiB body) → `{accepted, capped}`. |
| `POST /v1/fleet/runs/{id}/git-token` | run | → `{token, expires_at}`, or 409 `no_app` with a reason (use the machine's git credentials). |
| `POST /v1/fleet/runs/{id}/finish` | run | `{exit_code, summary, branch, head_sha, error, log_tail, auth_failed}` → 204. |

```rust
// src/shared/fleet.rs
pub struct ClaimedRun {
    pub run: Uuid, pub epoch: i64, pub token: String, pub expires_at: OffsetDateTime,
    pub task: Uuid, pub short: String, pub project_key: String, pub repo_url: String,
    pub base_branch: Option<String>, pub harness: String, pub purpose: String,
    pub slot: u32, pub prompt: String,
}
```

The server writes the prompt (spec's fixed prompt, with the follow-up and retry lines), so
the wording changes without a node upgrade. Rate limits are the per-token buckets that exist;
a node uses about 4 requests a minute when idle.

## 5. Server: store area, services, scheduler

### 5.1 Store area `fleet`

Files: `src/store/fleet.rs` (types: `FleetNode`, `FleetRun`, `RunStatus`, `RunOutcome`,
`NewRun`, `ClaimOffer`, `HeartbeatReport`, `HeartbeatReply`, `RunEnded`, `QueueRefusal`;
`LIVE_STATUSES`), `src/store/{sqlite,postgres}/fleet.rs`, delegates in each `mod.rs`,
`src/store/metered.rs`, `tests/common/pausing_store.rs`. Methods (all `now` from Rust):

| Method | Rule (one statement or transaction) |
|---|---|
| `fleet_queue_run(&NewRun)` | Inserts `queued` if the task is eligible (5.3), under the partial unique index; `QueueRefusal` with the reason otherwise. Records `queued`. |
| `fleet_claim(node, &ClaimOffer, token_hash, now)` | Picks the oldest highest-priority `queued` run in scope whose harness the node offers at an accepted version, while the node is `active`, online and its live runs < capacity; sets `claimed`, `node_id`, `node_name`, lowest free `slot`, `lease_epoch + 1`, `lease_expires_at = now + RUN_LEASE`, inserts the run token and its grant. Postgres `FOR UPDATE SKIP LOCKED`; SQLite `BEGIN IMMEDIATE` as `claim_next_task` does. |
| `fleet_heartbeat(node, &HeartbeatReport, now)` | Updates the node row; renews `lease_expires_at` of listed live runs `WHERE node_id = ? AND lease_epoch = ?`; returns drain and the listed runs that are no longer live (to cancel). |
| `fleet_phase(run, epoch, phase, now)` | Guarded on live status and epoch. |
| `fleet_append_log(run, epoch, chunks, cap, now)` | Inserts while `log_bytes < cap`; bumps `log_bytes`; records `log_capped` once. |
| `fleet_finish(run, epoch, &Finish, now)` | Guarded on live status and epoch: `finished`/`failed`, outcome (5.4), revokes the run token, returns `RunEnded`. |
| `fleet_cancel(run or task, by, now)` | Any live run → `cancelled`, token revoked. |
| `fleet_expire(now, max_retries)` | Leases past → `lost`; past `max_runtime` → `timed_out`; inserts the retry row (`attempt + 1`, `retry_of`) in the same transaction when under `max_retries` (lost only). Returns the ended runs. |
| `fleet_nodes`, `fleet_runs(filter)`, `fleet_run`, `fleet_run_events`, `fleet_run_logs(run, after_seq, limit)`, `fleet_set_node_status` | Reads and the drain/undrain/remove write. |
| `fleet_put_github_token`, `fleet_github_token`, `fleet_github_tokens_to_revoke(now)`, `fleet_mark_github_token_revoked` | Sealed rows (6). |
| `fleet_prune_logs(before, limit)` | Batched delete by age. |

Constants in `src/store/fleet.rs`: `RUN_LEASE = 2 min`, `NODE_OFFLINE_AFTER = 90 s`,
`LOG_CAP_BYTES = 2 MiB`, `LOG_LINE_MAX = 8 KiB`.

### 5.2 Task reservation (in the existing claim)

One SQL fragment, `unreserved!()`, in `store/{sqlite,postgres}/tasks.rs`:

```sql
NOT EXISTS (SELECT 1 FROM fleet_runs fr
             WHERE fr.scope_id = ?1 AND fr.task_id = tasks.id
               AND fr.status IN ('queued','claimed','preparing','running')
               AND fr.run_token_id IS DISTINCT FROM ?claimant_token)   -- sqlite: IS NOT
```

- Added to `claim_locked`'s `UPDATE … WHERE` (every branch) and to `claimable!`, so
  `task_claim {id}`, `task_claim {next}`, `claimable_tasks` (autonomy pick-up and chain,
  sizing), pending wakes and the new-task fan-out all skip a reserved task; the run's own
  token passes.
- When the guarded update misses and a live run exists, `claim_locked` reads it into
  `ClaimAttempt.reserved_by: Option<(RunId, Option<String>)>`; `TaskService::claim` answers
  "reserved for fleet run run-1a2b3c4d (running on macmini); the human can cancel it".
- **Follow-up takeover** (manual in phase 2): a new branch in the same `WHERE`: the task is
  `claimed`, `planning`, `blocked`, `review` or `delivering`, its `owner_session_id` is the
  session of an **ended** run of this task, and the claimant's token is the task's live
  run's token. That branch keeps the task's status (the `CASE` gains an arm) and the claim
  event records `takeover: fleet`.
- **Human wins.** Force release, Mark done and cancel end the live run in the same
  transaction: `TransitionRequest` gains `end_live_run: bool`, which the store applies with
  one `UPDATE fleet_runs … SET status = 'cancelled'` before commit; the service then
  publishes `run_cancel`.

### 5.3 `FleetService` (`src/service/fleet.rs`)

- `request_run(task, harness, actor)`: the task's project must be a GitHub key
  (`delivery::links::is_github_key`); local projects are refused in words. Eligible when the
  task is `open` (or its claim lapsed), or, as a follow-up, held by the session of an ended
  run of this task in `claimed`/`planning`/`blocked`/`review`/`delivering`. `purpose` =
  `plan` for a `requires_plan` task without an approved plan, `followup` for a held task,
  else `work`. The button is available when at least one non-removed node offers the
  harness; an offline node does not hide it (the run waits, and Needs you says why after
  `fleet.unclaimed_alert_minutes`).
- `claim`, `heartbeat`, `phase`, `log`, `finish`: thin wrappers that mint the run token,
  check epochs and publish events.
- **Settle** (after `fleet_finish`, `fleet_expire` and cancel): outcome from the task's state
  read after the run ended (`review`/`delivering`/`done` → `completed`; `planning` with a
  submitted plan → `plan_submitted`; `blocked` → `blocked`; not held by the run's session →
  `released`; still `claimed` or drafting by it → `no_progress`). Only `no_progress` releases
  the task: `TaskService::release_after_run(task, session, version)`, a guarded
  `unowned_transition_at(… [Claimed, Planning] → Open …)` that holds only while the run's
  session still owns it, with the history note "fleet run R ended without completing;
  released". Then revoke the run's GitHub tokens (6).
- `auth_failed` in `finish`: the run is `failed` with `error = "harness login expired"`, and
  the node's harness entry reads `needs_login` until a heartbeat reports it logged in.

### 5.4 Scheduler job

`src/embed/builtin.rs`: `FLEET_SCHEDULER = "fleet-scheduler"`, added to `RESERVED`,
`JobSpec::every(FLEET_SCHEDULER, 15 s, Arc::new(FleetScheduler)).on_workers().per_scope()`.
Each pass:

1. `fleet_expire(now, fleet.max_retries)` → for each ended run: settle (5.3), publish
   `run_cancel` for `timed_out` (the node kills the tree), publish `run_queued` for retries.
2. Revoke GitHub tokens of ended runs not yet revoked (`fleet_github_tokens_to_revoke`).
3. Once an hour (the pass checks `now.minute() < 1`-style bucket in memory): prune logs older
   than `fleet.log_retention_days`, 1000 rows a batch.

Every write is guarded, so two workers running the same pass change each run once. "Unclaimed
too long" and "node offline" are computed on read by Needs you; no write.

### 5.5 Settings (`src/settings.rs`)

| Key | Kind | Default | Per project |
|---|---|---|---|
| `fleet.default_harness` | `Choice(["claude-code","codex"])` | `claude-code` | yes |
| `fleet.max_runtime_minutes` | `Int 10..=1440` | 120 | yes |
| `fleet.max_retries` | `Int 0..=5` | 1 | yes |
| `fleet.unclaimed_alert_minutes` | `Int 1..=1440` | 10 | yes |
| `fleet.keep_workdir_hours` | `Int 0..=720` | 24 | no |
| `fleet.log_retention_days` | `Int 1..=365` | 14 | no |

`fleet.labels` and `fleet.placement` wait for their phases (no `Kind::StringList` yet).

## 6. GitHub token flow

- `AppClient::mint_scoped(app, installation, account, repo_name, permissions, now)`: the
  same `POST /app/installations/{id}/access_tokens` with body
  `{"repositories":[name],"permissions":{…}}`. Permissions: `contents: write`,
  `pull_requests: write`, `metadata: read`, plus `checks: read`, `actions: read`,
  `statuses: read` and `workflows: write` only when the installation grants them
  (`shared::github_permissions::missing_from_grants`), so CI fixes can read logs.
- `AppClient::revoke_installation_token(token)`: `DELETE /installation/token` with the token
  as auth; 204 and 401 both mean "gone".
- `CredentialResolver::mint_for_run(repo)`: `app_tier(repo, TokenPurpose::Merge)` without the
  shared `TokenCache`; `None` when `delivery.write_credential = pat`, no installation covers
  the repo, or no `AXL_SECRET_KEY` (the token must be sealed to be revocable after a restart).
- `POST …/git-token`: the newest unrevoked row whose `expires_at - 5 min > now` is opened and
  returned; else mint, seal (`seal_credential`, AAD `axl/fleet-github-token/v1|<run id>`),
  insert, return. Two helpers racing mint two tokens; both are revoked at settle. `None` from
  the resolver → 409 `no_app` with the reason; the node then uses the machine's own git and
  `gh` credentials and logs "using this machine's GitHub credentials: <reason>" as a run
  event.
- **Credential helper.** `axl node git-credential get` reads `AXL_SERVER_URL`, `AXL_TOKEN`,
  `AXL_FLEET_RUN` and `AXL_FLEET_EPOCH` from its env, calls `git-token`, prints
  `username=x-access-token\npassword=<token>\n`; on `store`/`erase` it does nothing. The
  executor sets it for the harness through env only, never `.git/config`:
  `GIT_CONFIG_COUNT=2`, `credential.helper=` (resets inherited helpers),
  `credential.https://github.com.helper=!<abs axl> node git-credential`.
- **`gh` shim**: `<tmp>/bin/gh`, first on the harness `PATH`:
  `GH_TOKEN="$(<axl> node git-credential --print-token)" exec <real gh> "$@"`. With `no_app`
  the shim is not installed.
- Revoked at settle (5.3), by the scheduler for lost runs, and never shared between runs.

## 7. Node daemon (client half, `axl node`)

### 7.1 Files

| File | What |
|---|---|
| `src/node/mod.rs` | `run()`: the daemon loop (stream + 30 s claim poll + 30 s heartbeat + child supervision). |
| `src/node/config.rs` | `~/.axl/node.toml` and `~/.axl/node-token` (0600): read, write, defaults. |
| `src/node/harness.rs` | Per-harness: probe (`--version` with `bridge::adapters::codex::codex_version` reused for Codex; `claude --version`), login probe, command line, env, summary extraction, auth patterns. |
| `src/node/exec.rs` | `exec-run`: prepare, spawn, stream logs, finish, wipe. |
| `src/node/git_credential.rs` | The helper and `--print-token`. |
| `src/node/api.rs` | HTTP calls on `client::api::Api` (new methods `fleet_*`), SSE via the reader `axl watch` uses. |
| `src/cli/node.rs` | Clap commands; `src/main.rs` gains `Command::Node`. |
| `src/shared/fleet.rs` | Wire types, `MIN_VERSIONS`, `AUTH_PATTERNS`, status names. |

`src/lib.rs`: `pub mod node;` outside the `server` gate. `cargo check -p axl` must stay clean.

### 7.2 Commands

`axl node enroll --code C [--name N] [--server URL]` (device flow later; the code covers
the self-hosted case), `axl node run`, `axl node status`, `axl node drain` / `undrain`
(an immediate heartbeat with `drain: true` / `false`, so no extra route; the UI's buttons write the same node status),
`axl node exec-run --run R` (hidden; the daemon's child), `axl node git-credential`
(hidden), `axl service install --node` / `uninstall --node`. `axl uninstall` drains and
waits for active runs (`--force` skips the wait). Man pages are regenerated
(`tests/cli_man.rs`, `AXL_BLESS=1`).

`~/.axl/node.toml` as the spec shows, plus `allow = ["Bash(cargo:*)", …]` for Claude's
`acceptEdits` fallback. `name` defaults to `hosts::machine_name`. One server per node.

### 7.3 Service unit

`src/daemon/mod.rs`: `UnitSpec` gains `label`, `unit_name` and `args`; the server unit keeps
`com.reyemtech.axle` / `axle.service` / `["serve"]`; the node unit is
`com.reyemtech.axle.node` / `axle-node.service` / `["node", "run"]`, logs in
`~/.axl/node.log`. `launchd_plist` and `systemd_unit` stop hard-coding `serve`. Existing
snapshots in `tests/daemon.rs` must not change for the server unit.

### 7.4 Daemon loop

- Start: wipe `work_root/*/tmp` and `work_root/*/cfg` left by a crash; probe harnesses;
  write `~/.codex/axl-fleet.config.toml` if Codex is offered (owned by axl, recorded in the
  install manifest so `axl uninstall` removes it).
- Claim when `free > 0` and not draining: on a `run_queued` hint and every 30 s.
- Spawn `axl node exec-run --run R` with `process_group(0)`; the claim reply (with the run
  token) goes to its **stdin** as JSON, never argv or the daemon's env.
- Heartbeat every 30 s lists children and their phase; `cancel` from the reply or a
  `run_cancel` hint → `killpg(SIGTERM)`, then `SIGKILL` after 10 s.
- A child that exits without having called `finish` (crash) → the daemon calls `finish`
  with `exit_code = -1`, `error = "executor crashed"`.
- Clean-up timer: remove `work_root/<run>` older than `keep_workdir_hours`.

### 7.5 `exec-run`

1. `work_root/<run>/` (0700) with `clone/`, `tmp/` (0700), `cfg/`. Phase `preparing`.
2. `git clone --filter=blob:none [--branch <base>] <repo_url> clone` with the helper env
   (or the machine's credentials after `no_app`). No mirror in phase 2 (D6).
3. Spawn the harness in `clone/` with the env in 9.4 and the command in 9.3. The run
   turns `running` when the harness's bridge creates its session (2.4); the executor reports no
   `running` phase itself, so the bind can never lose a race with it.
4. Read stdout/stderr line by line: truncate lines to 8 KiB, mask the run token and any
   GitHub token issued, batch to the server every 2 s or 32 KiB, stop sending when the
   reply says `capped` (keep the last 16 KiB in memory for the tail).
5. On exit: flush usage if the spike says hooks do not (9.6); read `branch` and `head_sha`
   (`git -C clone rev-parse --abbrev-ref HEAD` / `HEAD`, and the newest worktree under the
   clone or `../`, whichever has commits ahead of the base); summary (9.3); auth check (9.5);
   `finish`.
6. Wipe `tmp/` and `cfg/` always; keep `clone/` for `keep_workdir_hours`.

## 8. UI

New `src/ui/fleet.rs` (routes, views), `templates/fleet.html`, `templates/run.html`,
`templates/_run_row.html`; nav link **Fleet** (`src/ui/nav.rs`). All POSTs carry CSRF; every
state is a word, not only a colour or glyph.

- **Fleet page** `/ui/fleet`: nodes (name, "Online", "Offline since 14:02" or "Draining",
  harnesses with version and "Signed in" / "Needs sign-in", capacity "1 of 2 busy",
  permission profile in words ("Sandboxed: edits and listed commands only" / "Full: no
  prompts, no sandbox"), last heartbeat, axl version) with **Drain**, **Undrain**,
  **Remove** (revokes the node token); runs: queued, running, recent 50, each linking to its
  run page. A banner when `AXL_SECRET_KEY` is unset: "Runs use each machine's own GitHub
  credentials: set AXL_SECRET_KEY to give runs short-lived App tokens".
- **Connect** (`src/ui/connect.rs`, `templates/connect.html`): a **Node** choice issuing a
  `purpose: node` code and showing `axl node enroll --code …` then `axl service install
  --node`.
- **Task page** (`src/ui/task_page.rs`, `templates/task.html`): **Run on fleet** with a
  harness select (default `fleet.default_harness`), disabled with the reason in words ("No
  node offers Codex", "Local projects cannot run on a fleet", "Already running on macmini");
  "Run follow-up" label when the task is held by an ended run; the task's runs (status,
  outcome, node, started, link); **Cancel run** on a live one.
- **Run page** `/ui/runs/{id}`: header (task, status and outcome in words, node and slot,
  harness, attempt, times, branch, head, PR link from the task), summary, events, log
  (`node` and `stderr` lines shown; `stdout` JSON lines folded behind "Show raw output"),
  live refresh by `hx-trigger="every 5s"` while the run is live, **Cancel run**, **Retry**
  on an ended run (queues a new run with `retry_of`).
- **Needs you** (`src/ui/needs.rs`): `Need::RunFailed` (failed, timed out, or lost after the
  last retry; **Retry**), `Need::RunUnclaimed` (queued past the alert, with why: no node
  online / no node offers the harness / every node draining / harness needs sign-in),
  `Need::NodeNeedsLogin` (one per node and harness: "Sign in to Claude Code on macmini:
  run `claude auth login` there"), `Need::NodeOffline` (offline while runs wait). Card keys
  `run-failed:<run>`, `run-unclaimed:<run>`, `node-login:<node>:<harness>`,
  `node-offline:<node>`; class `Decision` for login, else agent-side.
- **Board card** (`templates/_card.html`): "Running on macmini (claude-code)" or "Queued for
  the fleet" as text when the task has a live run (one batched read per board render, added
  to `bench_ui` expectations).

## 9. Harness table, environment and detection

### 9.1 Agent identity

Host `<node>.f<slot>` (`macmini.f1`), harness `claude-code` or `codex`. The run token's
sessions never register a wake channel (`WakeChannel::None` is the default already), so the
wake router and autonomy resume never reach them.

### 9.2 Prompt

The spec's fixed prompt, built by the server, plus "This is a follow-up run: <reason>" and
"A previous run pushed `<branch>`; continue from it" when they apply. Passed as the last
argv element (`claude -p <prompt>`, `codex exec … <prompt>`): it holds no secret.

### 9.3 Command lines (`local` credentials; spike results in 1.4)

| Harness | `sandboxed` (default) | `full` (opt-in per node) | Summary | Spike (1.4) |
|---|---|---|---|---|
| Claude Code | `claude -p <prompt> --output-format stream-json --verbose --mcp-config <cfg>/mcp.json --strict-mcp-config --permission-mode auto --permission-prompts none --settings <cfg>/settings.json --add-dir <run dir> -n run-<short>` (Q4; `settings.json` below) | same with `--dangerously-skip-permissions` instead of the two permission flags and no sandbox block | the **last line whose `type` is `result`**: its `result`, plus `is_error` (a plugin's `system` line can follow it) | verified: `auto` works headless, the sandbox applies under `-p`, the plugin MCP is suppressed, and `--verbose` is required |
| Codex | **not offered** until a follow-up spike passes. Candidate: `codex exec --json -C <run dir> --add-dir <run dir> -s workspace-write -p axl-fleet -o <tmp>/last.txt <prompt>`, with the clone a subdirectory of `<run dir>` and the profile pinning `approval_policy = "never"` | `codex exec --json -C <clone> --add-dir <run dir> --dangerously-bypass-approvals-and-sandbox -p axl-fleet -o <tmp>/last.txt <prompt>`: the only Codex profile in PR 2, and the Fleet page says so | `<tmp>/last.txt` | verified: the profile merges `env_vars` and network works in the sandbox. Failed: `-C <clone>` keeps `.git` read-only, and the user's `on-request` approvals escalate out of the sandbox |

Both harnesses start with stdin on `/dev/null`. Every run exports `GH_TOKEN` (the per-run App
token): under Codex the `PATH` shim loses to the login shell's `PATH` (S8). The shim stays for
Claude and for refreshing the token.

`<cfg>/mcp.json` names the absolute path of the **installed** `axl` (the one that wrote
`~/.axl/install-manifest.json`; see 1.4) and `["bridge","--harness","claude-code"]`;
no secret is written to it (the env carries the token).

Under `acceptEdits` the allow list must include `mcp__axle__*` (S5). The default profile uses
`auto`, which needs no allow list.

**Claude Code `sandboxed` profile (owner decision Q4).** Verified under `claude -p` with Claude
Code 2.1.351, which is `shared::fleet::MIN_VERSIONS` for `claude-code` (the spike's version,
replacing the earlier 2.1.259 floor; `codex` is 0.179.0). The sandbox blocks credential reads
such as `~/.ssh` by default, so the clone uses HTTPS with the credential helper.
`<cfg>/settings.json`:

```json
{
  "permissions": { "denyInsteadOfPrompting": true },
  "sandbox": {
    "enabled": true,
    "failIfUnavailable": true,
    "allowUnsandboxedCommands": false,
    "filesystem": { "allowWrite": ["<run dir>", "<CARGO_HOME>", "<CARGO_TARGET_DIR>"] },
    "network": { "allowedDomains": ["github.com", "api.github.com", "*.githubusercontent.com",
      "<Axle server host>", "crates.io", "static.crates.io", "index.crates.io",
      "registry.npmjs.org", "pypi.org", "files.pythonhosted.org"] }
  }
}
```

The spike (S5 f) confirmed that the sandbox applies under `claude -p`: a write outside
`allowWrite` and a fetch to a domain not in `allowedDomains` were both denied without a prompt.

### 9.4 Environment and session mode

Harness env = the daemon's env plus `AXL_SERVER_URL`, `AXL_TOKEN` (run token), `AXL_HOST`
(`<node>.f<slot>`), `AXL_FLEET_RUN`, `AXL_FLEET_EPOCH`, the `GIT_CONFIG_*` helper vars and
`PATH` with the shim. Minus `AXL_SESSION`.

`src/session_mode.rs` gains `fleet_run(env, codex_argv) -> bool`: `AXL_FLEET_RUN` is set, or
the Codex ancestor's argv has `-p axl-fleet` / `--profile axl-fleet`. When true the bridge
enrols at start (`Enrol::AtStart`) and the hooks run normally even under `codex exec`.
`~/.codex/axl-fleet.config.toml` (written by the daemon) forwards the five variables:

```toml
[mcp_servers.axle]
env_vars = ["AXL_SERVER_URL", "AXL_TOKEN", "AXL_HOST", "AXL_FLEET_RUN", "AXL_FLEET_EPOCH"]
[sandbox_workspace_write]
network_access = true
```

### 9.5 Auth-error detection

Two signals, both cheap and token-free:

1. **Re-probe.** After a non-zero exit, run the harness's status probe (`claude auth status
   --json`, `codex login status`; exit 1 = signed out, verified in 1.1). Signed out →
   `auth_failed = true`.
2. **Patterns.** If the probe still says signed in (a revoked refresh token can look valid
   locally), match the last 64 KiB of output against `shared::fleet::AUTH_PATTERNS[harness]`,
   filled from the spike's S3 fixtures (`tests/fixtures/fleet/`; the patterns are listed in 1.4).

`auth_failed` marks the node's harness `needs_login`; the daemon stops offering it and
re-probes every 5 min, offering it again when the probe passes.

### 9.6 Usage

Hooks post usage under the run token as for any session. S10 showed that this works for Claude
Code but posts nothing for Codex (`codex exec` hooks are silent). So for Codex runs, `exec-run`
calls `usage::collect` for the session's transcript with the run token before wiping, as the
`SessionEnd` hook does. No `fleet_run_usage` table in phase 2:
usage rolls up per session and task as today.

### 9.7 Commit and PR identity

Commits use the node machine's git identity (its global `user.name`/`user.email` and signing
config), exactly as an interactive session on that machine. No trailer or footer names the
fleet or a tool. Delivery and review read the PR author in three places
(`delivery/engine/decide/auto_complete.rs`: a review by the PR author does not count;
`findings_note.rs`: the author's thread comments are not feedback; `review_round.rs`: Axle's
own requests are recognised by a bot author). With the per-run App token, `gh pr create`
makes the **App bot** the PR author; none of those rules breaks (Axle's App posts requests,
not reviews; the human's reviews still count). See owner question 1.

## 10. Security

- **Principals.** Node token: heartbeat, claim, stream; refused at `/mcp` and agent routes.
  Run token: an agent for its own session plus its own run's routes; expires at max runtime
  + 15 min; revoked at every end. Agent tokens: refused on fleet routes.
- **Scope.** Every fleet table is scoped with forced RLS; claims run in the node token's one
  scope; enrollment never grants a node a second scope.
- **Secrets on the node.** The node keeps only `~/.axl/node-token` (0600). The run token and
  GitHub tokens live in the executor's memory, the harness env, and nowhere on disk; they are
  masked in uploaded logs. The clone's `.git/config` never holds a token. `tmp/` and `cfg/`
  are wiped at run end and at daemon start.
- **GitHub.** Per-run, repo-narrowed, permission-narrowed App tokens, sealed at rest under
  `AXL_SECRET_KEY`, revoked at settle and on loss. Without the key, or with a PAT write
  credential, tenant nodes use their own machine credentials and the run says so.
- **Interactive sessions on the same machine** are untouched: the fleet agent is
  `<node>.fN`, its session is bound to the run token, and the Codex profile is opt-in by
  argv.
- **Process tree.** Each run is its own process group; cancel, timeout and loss kill it.
- **What a run can still do:** anything the machine's login and one repository's push
  access allow, for the run's life. `sandboxed` narrows it; `full` is opt-in per node.
- **Audit.** Run events (queued, claimed, preparing, session bound, running, log capped,
  finished, lost, retried, cancelled by whom), node enrollment, drain and removal are
  append-only.
- `docs/security.md` gets a Fleets section with this list.

## 11. Tests

| File (area) | Covers |
|---|---|
| `tests/store_fleet.rs` (`store_work`), all `store_matrix!` | queue refusals; one live run per task under races (two `fleet_queue_run` at once, one wins); claim picks priority then age; capacity and slot uniqueness; harness and version filter; draining and offline nodes claim nothing; lease renewal only with the right epoch; expiry → lost + retry row in one transaction; `max_retries`; timeout; finish guarded on epoch; log cap; session bind on `create_session`; GitHub token rows; prune. |
| `tests/store_tasks.rs` additions (`store_work`) | reservation refuses other tokens in `claim_task`, `claim_next_task`, `claimable_tasks`; the run's token passes; follow-up takeover keeps status; force release / Mark done cancel the live run in the same transaction. |
| `tests/store_tokens.rs` and `tests/store_enroll.rs` additions (`store`) | expired token refused; kinds; listings hide node and run tokens; node enrollment inserts token + node row atomically. |
| `tests/http_fleet.rs` (`server`) | route-kind matrix (node on `/mcp` 403, agent on fleet 403, run on another run 403); claim 200/204; 409 `run_lost` after expiry; heartbeat cancel list; stream hint on queue; git-token with a mock GitHub (narrowed body asserted), `no_app` without `AXL_SECRET_KEY`. |
| `tests/github_app.rs` additions (`delivery`) | `mint_scoped` body; `revoke_installation_token`. |
| `tests/fleet_scheduler.rs` (`engine`) | pass is idempotent across two runs; settle outcomes from each task state; only `no_progress` releases. |
| `tests/node_exec.rs` (`client`) | daemon + `exec-run` against an in-process test server with `fake_bin` `claude`, `codex`, `git` and `gh`: env passed, token on stdin not argv, `.git/config` has no token, log masking and batching, cap, summary extraction per harness, auth re-probe path, cancel kills the group, crash → `finish` by the daemon, wipe at start. |
| `src/session_mode.rs` unit tests | fleet override by env and by `-p axl-fleet`. |
| `src/node/harness.rs` unit tests | command lines per profile; `AUTH_PATTERNS` against `tests/fixtures/fleet/*` from the spike. |
| `tests/daemon.rs` additions (`cli`) | node plist and unit text; server unit text unchanged. |
| `tests/ui/fleet.rs` (`ui`) | Fleet page states in words, Drain/Undrain/Remove with CSRF, Connect node code, Run on fleet enabled/disabled reasons, Cancel run, run page, the four Needs you cards and their hides, board card text. |
| Existing catalogue tests | `migrations`, `store_scope`, `pg_rls`, `store_archive`, `sqlite_scope_lint`, `cli_man`, `mcp_catalog` (no tool change), `misc::every_test_file_is_in_an_area`. |

Each new test file gets its `#[path]` line in `tests/areas/<area>.rs` and a row in
`scripts/ci/test-units.sh`. Postgres matrix runs locally for PR 1 (store behaviour).

## 12. Docs (same PR as the change)

- PR 1: `docs/http-api.md` (`/v1/fleet/*`, token kinds, `wrong_token_kind`, `run_lost`),
  `docs/architecture.md` (the `fleet` area, scheduler job, reservation), `docs/security.md`
  (Fleets section), `docs/configuration.md` (the six `fleet.*` settings),
  `docs/mcp-tools.md` (`task_claim`'s "reserved for fleet run" refusal).
- PR 2: `docs/cli.md` (`axl node …`, `axl service install --node`), `docs/fleets.md` (new:
  what a node is, enroll, service unit, permission profiles, what runs where, the Codex
  profile file, troubleshooting), `docs/troubleshooting.md` (needs sign-in, `run_lost`,
  no App token), `docs/harnesses/` notes for Claude Code and Codex.
- PR 3: `docs/web-ui.md` (Fleet page, run page, Run on fleet, Needs you cards),
  `docs/getting-started.md` (one paragraph pointing to `docs/fleets.md`), `README.md`
  feature list line.

## 13. PR breakdown

Three PRs, each releasable; the one migration pair is in PR 1, so PRs 2 and 3 carry no
schema change and can never gate a release on a migration.

1. **`feat: fleet run queue and node API`** (server half). Migration pair; token kind and
   expiry; node enrollment; `fleet` store area with both backends, metered and pausing
   delegates; reservation in the claim; `FleetService`, settle; `/v1/fleet/*`; scheduler job;
   GitHub `mint_scoped`/revoke and the git-token route; settings; catalogue chores; tests;
   PR 1 docs. Releasable: nothing can enroll a node yet (the Connect choice is in PR 3), so
   the release only adds empty tables, two columns and unreachable routes; the reservation
   guard is a no-op without runs.
1b. **`feat: automatic fleet follow-ups`** (server, owner decision Q3). A review, CI or
   merge-queue follow-up on a task an ended run holds queues a `followup` run (within the
   node's tier and concurrency limits). Stacked on PR 1; lands before PR 3. **As built:** no
   migration. The follow-up round (`pr_followup:<kind>` engine mark, `claim_round`'s guarded
   insert) is the pending trigger: `settle_followups` opens review, CI and merge-queue rounds
   on a task a fleet run's session holds without a subtask when an active, online node offers that
   run's harness signed in; while the run is live they wait, and once it ended the next
   projection queues one `followup` run (`service::fleet::queue_followup`, reason
   `followup`, a run id derived from the round so a crash between queueing and recording cannot queue it twice) and records it on the round (`run`), so each round is dispatched once. A round whose run ended
   with the PR still unclean and no run of the task live falls back to the subtask path. The
   node's capacity applies at claim. No eligible node, a fork or an agent's task: the subtask
   path is unchanged. `work.autonomy` does not gate it (owner decision Q3).
2. **`feat: axl node daemon`** (client half). After the spike. `src/node/`, `src/cli/node.rs`,
   `shared::fleet` wire types (moved there in PR 1 if PR 1 needs them first), session-mode
   fleet override, unit generalisation and `--node`, uninstall, man pages, node tests,
   PR 2 docs. Releasable: `axl node enroll` works with a code minted by the API (tests do
   this), but users reach it through PR 3's UI.
3. **`feat: Fleet page, Run on fleet and run page`** (UI). Connect **Node**, Fleet page, task
   page button and runs, run page, Needs you cards, board text, UI tests, PR 3 docs. This
   switches the feature on.

PRs 2 and 3 touch different files and can be built in parallel after PR 1; PR 3 is
merged last. Hot files: PR 1 touches `store/{sqlite,postgres}/tasks.rs` and `sessions.rs`
(`claim_locked`) and `store/{sqlite,postgres}/agents.rs` (`create_session`); land it in a quiet window and rebase the queue after.

## 14. Risks

| Risk | Mitigation |
|---|---|
| A harness flag behaves differently headless than its help says. | Spike first; the harness is offered only when its row is confirmed; `MIN_VERSIONS` pins what was tested. |
| `codex exec` one-shot detection silences hooks and the bridge. | The fleet override (9.4), tested both by env and by argv. |
| Codex's sandbox blocks `git push`. | Profile sets `network_access`; spike S7 (c); else Codex only with `full`. |
| Claude `auto` mode is unavailable on some accounts headless. | Fallback to `acceptEdits` + `allow` list; the Fleet page shows the profile in words. |
| A run using the machine's global config picks up the user's plugins, CLAUDE.md and hooks. | Accepted for `local` (same as a second interactive session); `--strict-mcp-config` keeps one Axle server; isolation comes with vault credentials in phase 3. |
| Extra statement in `create_session` and `claim_locked` slows hot paths. | Partial indexes on `run_token_id` and the live-run task index; `bench_ui` and `pg_round_trips` budgets checked in PR 1. |
| Lost runs push after their token is revoked. | Lost runs' GitHub tokens are revoked by the scheduler; `run_lost` makes the node kill the tree. Machine-credential runs (no App) cannot be cut off server-side; the Fleet page says so. |
| Two schedulers on two workers race. | Every scheduler write is guarded on status and epoch; tests run the pass twice. |
| Logs fill the database. | 2 MiB per run, 8 KiB per line, 14-day retention, batched prune. |
| The node daemon on a laptop sleeps mid-run. | Lease expiry → `lost` → retry elsewhere; the laptop's next call gets `run_lost`, kills and wipes. |

## 15. Author's decisions

- **D1. No `client` feature.** The node daemon is always compiled (phase 1 D1); the `thin`
  CI job keeps it free of server imports.
- **D2. Scheduler as a `JobSpec` on workers, per scope**, not leader-only:
  `OncePerCluster` is not supported yet and the writes are guarded.
- **D3. Session bind through the token**, in `create_session`, not a header or a first-call
  hook in the MCP layer.
- **D4. Reservation through the run's token** (`run_token_id`), not its session, so the run's
  harness can claim before its session is bound.
- **D5. Follow-ups are automatic (owner decision Q3, superseding the manual-only draft).**
  A review, CI or merge-queue follow-up on a task an ended run's session holds queues a
  `followup` run by itself (within the node's tier and concurrency limits) that takes the task
  over; **Run on fleet** on such a task does the same by hand. No **Run follow-up** card. PR 1
  ships the takeover (the claim branch and `followup` queueing); the trigger machinery is the
  server-side PR 1b.
- **D6. No bare mirror and no affinity.** `git clone --filter=blob:none` is cheap; the
  mirror's GC hazards and the 20 s affinity window are not worth it yet.
- **D7. Lease renewed by the heartbeat only**, not by the run's MCP traffic.
- **D8. The server writes the prompt** and returns it in the claim.
- **D9. Run tokens are revoked, never deleted**: sessions keep referencing them (the spec's
  7-day prune would break that foreign key).
- **D10. Without `AXL_SECRET_KEY` fleets still work** on tenant nodes with machine git
  credentials, instead of being off, and the Fleet page shows a banner (owner decision Q2).
- **D11. `local` runs use the global harness config**; per-run `CLAUDE_CONFIG_DIR` /
  `CODEX_HOME` would sign the harness out (verified, 1.1).
- **D12. Auth detection = re-probe first, patterns second.**
- **D13. Log format:** raw lines, `stdout`/`stderr`/`node`, 8 KiB per line, ≤ 64 KiB per
  POST, 2 s / 32 KiB batches, 2 MiB per run, 16 KiB tail with `finish`. Transcript excerpts
  are phase 4's parser over the same stream.
- **D14. Plain-text `reason`, `purpose`, `outcome`** columns without `CHECK`, so later
  phases add values with no rebuild migration.
- **D15. Enrollment by code only** in phase 2 (`--device` later).
- **D16. One migration pair in PR 1**; the columns of later phases wait for them.
- **D17. Extra read permissions on the run's GitHub token** (`checks`, `actions`,
  `statuses`), when granted, so a run can fix CI.

## 16. Owner decisions (2026-12-21)

1. **PR author on fleet runs: the GitHub App bot**, with a token minted per run (§6). Commits
   stay authored by the machine's git identity; the delivery rules that read the PR author
   hold (9.7).
2. **No `AXL_SECRET_KEY`: fall back** to the node machine's own git and `gh` credentials
   (`git-token` answers 409 `no_app`), and the Fleet page shows a banner saying so. Hosted
   runners (phase 6) will require the key.
3. **Follow-ups are automatic in phase 2.** A review, CI or merge-queue follow-up dispatches a
   fleet run by itself, within the node's tier and concurrency limits; there is no **Run
   follow-up** card or button. The pending-trigger machinery planned for phase 5 moves into
   this phase. PR 1 carries the takeover (the claim's follow-up branch, `followup` runs and
   their queueing); the trigger dispatch lands in PR 1b (server side, stacked on PR 1, before
   PR 3), because it hangs off the delivery engine's follow-up path rather than the
   scheduler's lease pass.
4. **Claude Code's `sandboxed` profile:** `--permission-mode auto --permission-prompts none`
   (Claude Code 2.1.259 or newer, pinned in `MIN_VERSIONS`), `permissions.denyInsteadOfPrompting:
   true`, `sandbox.enabled`, `sandbox.failIfUnavailable: true`,
   `sandbox.allowUnsandboxedCommands: false`, `allowWrite` covering the worktree and the cargo
   directories, and `allowedDomains` covering GitHub, the Axle server and the package
   registries (9.3). The spike must confirm the sandbox applies under `claude -p` (S5 f).
