# Several subscription accounts per harness

Task axl-5667c7f6. Plan option A was approved on 2026-12-29: account dirs link the shared
harness config, and `axl install` is unchanged.

## Goal

A machine with two Claude or two Codex subscriptions can pick one per session
(`axl codex --account work`). As an opt-in, Axle can pick an account with headroom at a
fresh launch. Axle never reads, copies or proxies subscription tokens, and it never switches a
running session.

## What already existed

- **The server already handles several accounts.** It keys on
  `AccountKey { host, harness, account_ref }` and keeps `account_limits` and
  `session_limit_accounts`. Wake routing already ranks sessions by their own account's
  headroom. This design needs no server change and no migration.
- **Clients sent `default` at three of their four reporting points.** The statusline also
  read `~/.claude.json` and ignored `CLAUDE_CONFIG_DIR`, which misattributed readings.
- **`CLAUDE_CONFIG_DIR` and `CODEX_HOME` fully isolate a login.** Fleets already use them.

## Decisions

### Isolation: one harness config dir per account

- A named account is `~/.axl/accounts/<harness>/<name>/` (mode 0700), for `claude` or
  `codex`. A launcher hands it to the harness as `CLAUDE_CONFIG_DIR` or `CODEX_HOME`, and sets
  `AXL_ACCOUNT=<name>`.
- `default` means the harness's own normal dir (`~/.claude`, `~/.codex`). It is never a dir
  under `~/.axl/accounts`.
- `~/.axl/accounts.toml` holds only machine-local settings: the default account per harness
  and `auto_switch` (false unless the owner turns it on).
- Named launches strip `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and
  `CLAUDE_CODE_OAUTH_TOKEN`. A saved account then never falls back to another login.
- Credentials, `.claude.json`, sessions and history stay private to each account dir. The
  harness's own login writes them (`claude auth login --claudeai`, `codex login`). `axl
  account list` tells "signed in" from Codex's `auth.json` existing, or from Claude's
  `.claude.json` naming an `oauthAccount`. It never reads a token.

### Shared config: symlinks into the normal dir

- Each account dir symlinks the non-credential config of the normal dir:
  - Claude Code: `settings.json`, `CLAUDE.md`, `skills`, `commands`, `agents`, `plugins`.
  - Codex: `config.toml`, `AGENTS.md`, `prompts`, `skills`.
- So Axle's plugin, MCP server, hooks and statusline reach every account through the existing
  `axl install`, with no install change. Plan option B (a full `axl install` into each account
  dir) was about three times the code, and settings would drift between accounts.
- Only entries the normal dir has are linked, at `add` and at each launch. An entry the
  account dir already has is never replaced.
- `axl account remove` runs the harness's own logout first, so a keychain entry goes too.
  Then it deletes the dir; `remove_dir_all` removes the links themselves, not their targets.

#### Spike: do the harnesses write through the links?

This was the risk that decided between A and B. It was checked in a throwaway `HOME`; no
real config was touched and no account was signed in or out.

| Harness | Check | Result |
|---|---|---|
| Claude Code 2.1.351 | `CLAUDE_CONFIG_DIR=<account> claude plugin marketplace add <local dir>`, then `claude plugin install` | Wrote through the `settings.json` link and into the shared `plugins/`; the links stayed links. `.claude.json` was created in the account dir. |
| Codex 0.180.0 | `CODEX_HOME=<account> codex mcp add …` | Wrote through the `config.toml` link; the link stayed a link. |
| OpenCode 2.4.5 | not checked | Its config commands go through the shared background service. |

Also confirmed: `claude auth login` and `codex login [--device-auth]` exist, and neither
harness has an `--account` flag of its own.

### The user-scope caveat

Claude Code's `~/.claude.json` is per account, because it sits beside the credentials and
the account state. An install in user-scope mode keeps `mcpServers.axle` there, so named
accounts do not get the MCP server. The default plugin mode (a skills-dir plugin plus
`settings.json` hooks) reaches every account. This is documented in `cli.md` and the
claude-code harness doc.

### Attribution: one ref per account

- One helper, `accounts::Running::account_ref`, replaces the four reporting points:
  statusline, Claude SDK limit stop, Codex app-server, and Codex rollout.
- While a harness has no named accounts, its ref is unchanged: the hashed harness account id,
  else `default`.
- Once it has one, every account of it, the normal login included, reports under
  `sha256("axl-account:<harness>:<name>")[..16]`, never `default`. The server then never folds
  two subscriptions together.
- The statusline and billing detection read from `CLAUDE_CONFIG_DIR` / `CODEX_HOME` when
  those are set.

### The Codex account-file handoff

Codex starts MCP servers with only a few environment variables, so the bridge does not see
`AXL_ACCOUNT`. Codex hooks do see the app-server's environment; they already read
`AXL_CODEX_APP_SERVER` the same way. So each Codex hook that finds the bridge's session leaves
the name in `~/.axl/sessions/<harness-pid>.account`. That covers SessionStart and the later
PostToolUse and Stop events, so a SessionStart that ran before the bridge's session file
existed is caught up later. The bridge's Codex adapter reads the file when it builds a ref,
and the bridge's dead-pid cleanup removes it with the other `<pid>.*` files.

### OpenCode is excluded

`axl opencode` runs every chat on one shared OpenCode server, and so on one login. A
per-account data dir would need a server per account. That is out of scope for v1, and the
docs say so.

### Auto-switch (opt-in, off by default)

- It acts only on a fresh launch with no `--account`, never on a resume (Claude `--resume`,
  `-r`, `--continue`, `-c`; Codex `resume`, `fork`).
- An account is at its limit when its last local reading has a 5-hour or weekly window at
  95% or more whose reset has not passed.
- The default is kept unless it is at its limit. Otherwise the launch moves to the first other
  account that is signed in and whose last reading has room: the normal login first, then the
  named accounts by name. If none qualifies, the default stays. The switch prints one line
  saying why.
- The readings are `~/.axl/accounts/<harness>/.<name>.limits.json` (0600). The statusline
  reader and the Codex bridge write them while the harness has named accounts.
- Turning it on prints a warning: rotating subscriptions to get past usage limits may break the
  provider's terms.

## Out of scope (follow-ups)

- Re-auth through a temporary folder, and duplicate-account detection.
- A per-account label in the UI, which needs a migration.
- Headless, fleet and wake launches on a named account.
- Mid-session switching on a confirmed limit stop.
