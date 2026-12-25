# ACP executor spike (Fleets, axl-df7f8e02)

Research spike on 2026-12-25: should `axl node`'s executors drive Claude Code and Codex over
the Agent Client Protocol (ACP) instead of running the CLIs headless and parsing their JSONL?
No code was changed. Two adapters were probed locally in a credential-free container (see
"Local probe"). Sources are listed at the end; versions are as of 2026-12-25.

## Answer

**Later, not now.** ACP is real and well maintained, but for unattended Fleets runs it adds
little over what the headless path already gives us. It also brings a policy question for
Claude Code and a fast-moving Rust crate. Revisit it when one of the triggers below happens.
The smallest first step is then Codex only, behind `[docker] protocol = "acp"`, with the CLI
path kept.

| Question | Answer |
|---|---|
| Adapters exist and are maintained? | **Yes, both.** `@agentclientprotocol/claude-agent-acp` 0.119.2 and `@agentclientprotocol/codex-acp` 2.18.0, Apache-2.0, both pushed 2026-12-24, releases every few days. The `@zed-industries/*` packages are deprecated renames. |
| Decision-A credentials work? | **Codex: yes, documented.** "Both ChatGPT methods succeed at once when Codex already has a working ChatGPT login" (`auth.json` in `CODEX_HOME`). **Claude: probably, unverified.** The adapter runs Claude Code through the Agent SDK and recognises `CLAUDE_CODE_OAUTH_TOKEN` as an account login. It advertises no ACP auth methods, so the token must come from the env. The Agent SDK terms are the problem (see Risks). |
| What ACP adds for Axle | One event schema for both harnesses and an owner permission channel. Cancel, resume and the session ID mostly exist headless already (see the table below). |
| Rust crate? | **`agent-client-protocol` 5.10.0** (official, Apache-2.0, 8.2 M downloads), with `agent-client-protocol-rmcp` (rmcp `^3.4`, tokio `^1.52`; we are on rmcp 3.12 and tokio 1.54). It fits. But it had **four major versions in six months** (1.0 on 2026-06-24, 5.0 on 2026-11-02), and protocol v2 is in Preview. |
| Node.js in containers? | The adapters are Node (`engines: node >=22`), about **420 MB** of `node_modules` each, including their own copy of the CLI. The Claude adapter also ships standalone executables (no Node). The Docker image already installs the CLIs with npm, so Node is there anyway. |

## What ACP gives over the headless CLI, concretely

The node today runs `claude -p … --output-format stream-json --verbose` and
`codex exec --json …` (`src/node/harness.rs`). It streams the lines to the run log, reads
Claude's `result` line and Codex's `thread.started` (the session ID it stores), and stops a run
with SIGTERM to the process group, then SIGKILL after the grace (`src/node/mod.rs`).

| Feature | Headless today | Over ACP | Gain for Axle |
|---|---|---|---|
| Permission requests to the owner | None. Runs are unattended: `--permission-mode auto` with `--permission-prompts none` (or `--dangerously-skip-permissions`), and Codex bypasses its sandbox because the container is the sandbox. | `session/request_permission` with `allow_once`, `allow_always`, `reject_once`, `reject_always`. The client answers, and the turn waits for it. | **Only if we want it.** It needs a new owner-approval flow (server, UI, run lease kept alive while waiting). An unattended run that blocks on the owner is a regression for autonomy. Useful later as a "risky tool needs approval" mode. |
| Tool-call and progress events for the UI | Two different JSONL dialects (Claude `stream-json`, Codex `--json` items), which we only log as text. | One `session/update` schema: `tool_call` / `tool_call_update` with `kind` (read, edit, execute, …), `status`, `locations` (files and lines), diffs, `plan`, token usage. | **The real gain.** One parser for both harnesses, and a run page can show "edited `src/x.rs:42`", "ran tests" and a plan. We can get most of it by mapping the two JSONL dialects onto the same shape. |
| Cancel | SIGTERM to the group: Claude 0.47 s idle and 1.29 s mid tool call, Codex 0.27 s and 0.68 s (with `--init`), measured in the Docker spike. | `session/cancel` notification. The agent must stop and answer `session/prompt` with `stopReason: "cancelled"` after it has sent its last updates. | **Small.** A clean "cancelled" with the last tool call closed out, instead of an exit 143. We still need SIGTERM/SIGKILL for a hung adapter. |
| Resume | `claude --resume <id>` and `codex exec resume <id>` exist. | `session/resume` (no replay) and `session/load` (replays history as updates). Both adapters advertise both. | **Small** for Fleets, where runs are one-shot. Larger if a run is ever continued, e.g. a follow-up prompt into the same session. |
| Session ID | Claude's `session_id` in `stream-json`, Codex's `thread.started.thread_id`. | `session/new` returns `sessionId`. In the probe, Claude's was a UUID in Claude Code's own session-ID format. | **None.** We already have it. |
| Mid-run input | Not possible with `-p`/`exec`. | Steering extension (`_meta.steering`), unstable. | Later, for owner nudges into a live run. |

## Adapters

### Claude Code: `@agentclientprotocol/claude-agent-acp`

- 0.119.2 (2026-12-22), 0.120.0 on `main`. Previews on every push, stable releases every 1 to 5
  days. 2.9 k stars, 181 open issues. Apache-2.0. Repo moved from Zed to the
  `agentclientprotocol` org; `@zed-industries/claude-code-acp` and `claude-agent-acp` are
  deprecated.
- Built on `@anthropic-ai/claude-agent-sdk` (pinned **0.3.355**; the SDK was at 0.3.358 on
  2026-12-24, so two days behind). The SDK runs the Claude Code binary. The adapter can reuse an
  installed CLI via `CLAUDE_CODE_EXECUTABLE`, which must be **2.1.327 or newer**.
- Serves ACP v1 and v2 (Preview); `CLAUDE_AGENT_ACP_PROTOCOL=v1` pins v1.
- Auth: `authMethods: []` in the probe, so there is no ACP login. It uses whatever Claude Code
  finds: the env, a credentials file or `apiKeyHelper`. Its auth-status code names
  `CLAUDE_CODE_OAUTH_TOKEN` and `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR` as account logins.
- Our CLI flags map onto `session/new` `_meta.claudeCode.options` (the SDK's `Options`):
  settings, allowed and disallowed tools, hooks, MCP servers. `permissionMode` and `canUseTool`
  are managed by ACP, so the mode is set with `session/set_mode` (the probe offered `default`,
  `acceptEdits`, `plan`, `auto`). It applies the `cwd`'s `.claude/settings*.json` and runs its
  hooks without a trust prompt, as `claude -p` does.

### Codex: `@agentclientprotocol/codex-acp`

- 2.18.0 (2026-12-24). 652 stars, 181 open issues. Apache-2.0 (copyright JetBrains; GitHub shows
  "NOASSERTION" only because the LICENSE file has a custom header). Now TypeScript: it
  starts **`codex app-server`** and translates. It depends on `@openai/codex ^0.180.0`, the
  current release, so it tracks the CLI closely. It needs Codex **0.166.0 or newer**
  (`CODEX_PATH`). Codex has no native ACP; `app-server` (experimental) is its own protocol.
- Auth methods: `api-key` (`CODEX_API_KEY` / `OPENAI_API_KEY`), `chat-gpt` (browser, hidden by
  `NO_BROWSER=1`), `chat-gpt-device-code` (needs URL elicitation), `gateway`. An existing
  ChatGPT login in `CODEX_HOME` is used as is, so the Docker spike's read-only `auth.json`
  symlink should carry over. Not tried with a real login.
- Approval and sandbox are session options (`INITIAL_AGENT_MODE=agent-full-access` matches
  today's `--dangerously-bypass-approvals-and-sandbox`). Config goes through `CODEX_CONFIG` or
  `config.toml`; client MCP servers over stdio, HTTP or the ACP connection.

## Rust crate: `agent-client-protocol`

- Official SDK (`agentclientprotocol/rust-sdk`), 5.10.0 on 2026-12-22, 99 versions. It has
  roles for Client, Agent and Proxy, and `Client.v1()` / `.v2()` connection builders. There is a
  one-shot client example (`yolo_one_shot_client.rs`) shaped like our executor.
- The core crate is runtime-agnostic (futures, optional `async-process`). Tokio is a dev
  dependency only. `agent-client-protocol-rmcp` bridges to rmcp `^3.4` on tokio, so MCP-over-ACP
  could reuse our rmcp code. No dependency conflicts with `Cargo.toml` (rmcp 3.12, tokio 1.54).
- **Maturity risk:** majors 1, 2, 3 and 5 between June and November 2026. A Fleets executor
  should pin it exactly and use only the stable v1 surface.
- Alternative: ACP is plain newline-delimited JSON-RPC over stdio. A v1 client that only needs
  `initialize`, `session/new`, `session/prompt`, `session/cancel`, `session/update` and an
  answer to `session/request_permission` is a few hundred lines on `serde_json`.

## Risks

- **Anthropic's Agent SDK terms (blocking for Claude).** The Agent SDK overview says: "Unless
  previously approved, Anthropic does not allow third party developers to offer claude.ai login
  or rate limits for their products, including agents built on the Claude Agent SDK. Use the
  API key authentication methods … instead." The Claude adapter **is** an Agent SDK app. If
  Fleets, and the hosted runners in particular, drive it with an owner's `setup-token`
  subscription token, that looks like the case this sentence rules out. The current headless
  path runs Claude Code itself, which `setup-token` was made for. **Owner's decision needed**:
  either API keys only for Claude over ACP, or ask Anthropic first.
- **Adapter lag.** The Claude adapter pins an Agent SDK build. It was 3 patch releases behind
  on 2026-12-24, and a Claude Code feature reaches us only after the adapter bumps. Codex-acp
  floats on `^0.180.0`. Both release often, but every CLI upgrade now has a second component
  that can break it. We must pin and test both together in the image.
- **Node.js and image size.** Each adapter is about 420 MB installed (its own CLI copy
  included; `--omit=optional` plus `CLAUDE_CODE_EXECUTABLE` / `CODEX_PATH` drops the copy). The
  image has Node already for the npm CLIs. The Claude adapter's standalone binaries would avoid
  Node.
- **Features lost or changed.** Mostly none: the SDK loads `.claude/` skills, commands, memory,
  hooks and plugins as the CLI does, and both adapters take MCP servers and slash commands.
  What changes is control: permission mode, tool lists and sandbox settings go through ACP
  session options and `_meta` instead of the flags we tested in the harness spike (S5:
  `--permission-prompts none`, `--strict-mcp-config`, `--settings`, `-n`). Each has to be
  re-verified. Claude's `sandboxed` mode is the riskiest mapping.
- **Protocol churn.** v2 is in Preview. Both adapters negotiate down to v1, which is stable.
- **Hangs.** A turn waiting on `session/request_permission` blocks forever unless the client
  answers it. The executor must always answer, with a reject or `cancelled`, unless the owner
  flow exists.

## Recommendation

**Later.** Keep the headless CLI executors, and the Docker executor (axl-db0396ea) on the CLI
path. Revisit when one of these happens:

1. The owner wants tool approvals from the Axle UI for runs (the one thing headless cannot do).
2. Anthropic's terms allow subscription tokens through the Agent SDK for this use, or Claude
   runs move to API keys.
3. The Rust crate keeps one major version for about three months, or we write the small v1
   client ourselves.

Do now, at no protocol cost: shape the run's parsed events like ACP's `tool_call`
(`kind`, `status`, `locations`, `title`) when the run UI wants them. A later ACP path then
fills the same events.

**Smallest first step, when it is time:** `protocol = "cli" | "acp"` in `[docker]`, default
`cli`, **Codex first** (its auth is documented and has no terms question).

- Image: `@agentclientprotocol/codex-acp` pinned exactly, `--omit=optional`, with
  `CODEX_PATH` pointing at the image's Codex.
- Executor: `initialize` (v1), `session/new` with the clone as `cwd` and the axle bridge as a
  stdio MCP server, then `session/set_mode` to full access and one `session/prompt` with the
  claim prompt. Write `session/update` to the run log, and store `sessionId` where
  `thread_id` goes today. Answer every permission request with a reject.
- Cancel: send `session/cancel`, then wait for `stopReason: cancelled`. If the run has not
  stopped after `KILL_GRACE`, fall back to the existing SIGTERM/SIGKILL and `docker rm -f`.
- Tests: a fake ACP agent through `tests/common/fake_bin.rs`.

## Local probe

`node:22-slim` container, `--init`, `HOME` an empty directory, no credentials in the container
(on Linux, so no macOS Keychain either). Script: newline-delimited JSON-RPC over the adapter's
stdio, `initialize` (protocol 1), `session/new` with an empty temp `cwd` and no MCP servers,
then one `session/prompt`.

| | Claude adapter 0.119.2 | Codex adapter 2.18.0 |
|---|---|---|
| Install | `npm i` 417 MB | `npm i` 435 MB (plus `ca-certificates`) |
| `initialize` | 314 ms, protocol 1, `loadSession`, resume, fork, list, close, MCP http/sse/acp, `authMethods: []` | 770 ms, protocol 1, same session set, MCP http/acp, `authMethods: [api-key]` (chat-gpt hidden by `NO_BROWSER=1`) |
| `session/new` | **Succeeded** in 476 ms: UUID `sessionId`, modes, model/effort options, then `available_commands_update` and `auth/status_update` `unauthenticated` | `-32000 Authentication required` |
| `session/prompt` | `-32000 Authentication required`, no tokens spent | not reached |

So without a login, Claude fails at the prompt and Codex fails at `session/new`. An executor
should check auth with `auth/status` before it creates a session. No real login was used:
neither `setup-token` in the env nor `auth.json` was tried, and no prompt reached a model.

## Not verified

- A real run over ACP with `CLAUDE_CODE_OAUTH_TOKEN` (from `setup-token`) or with Codex's
  `auth.json`.
- How Claude's `sandboxed` settings, `--strict-mcp-config` and the run name map through
  `_meta.claudeCode.options`.
- Cancel timings over `session/cancel` compared with SIGTERM.
- Whether Anthropic considers an owner's own `setup-token` in a self-hosted node to be
  "offering claude.ai login". This needs the owner or Anthropic.

## Sources

- ACP overview and method list: https://agentclientprotocol.com/protocol/overview
- ACP session setup (`session/new`, `session/load`, `session/resume`): https://agentclientprotocol.com/protocol/v1/session-setup
- ACP prompt turn and cancellation: https://agentclientprotocol.com/protocol/v1/prompt-turn
- ACP tool calls and permission requests: https://agentclientprotocol.com/protocol/tool-calls
- Claude adapter: https://github.com/agentclientprotocol/claude-agent-acp (README; `src/auth-status.ts`; `src/new-session-meta.ts`; `package.json` `minimumClaudeCodeVersion`)
- Claude adapter on npm: https://www.npmjs.com/package/@agentclientprotocol/claude-agent-acp
- Codex adapter: https://github.com/agentclientprotocol/codex-acp (README; `docs/authentication.md`; `package.json` `minimumCodexVersion`)
- Codex adapter on npm: https://www.npmjs.com/package/@agentclientprotocol/codex-acp
- Deprecated packages: https://www.npmjs.com/package/@zed-industries/claude-code-acp, https://www.npmjs.com/package/@zed-industries/codex-acp
- Rust SDK: https://github.com/agentclientprotocol/rust-sdk, https://crates.io/crates/agent-client-protocol, https://crates.io/crates/agent-client-protocol-rmcp
- Agent SDK overview (auth terms): https://code.claude.com/docs/en/agent-sdk/overview
- Docker executor spike (signals, mounts, logins): `docs/superpowers/specs/2026-12-24-docker-executor-spike.md` on `feat/axl-db0396ea-recipe-docker`
- Current executor: `src/node/harness.rs`, `src/node/exec.rs`, `src/node/mod.rs`
