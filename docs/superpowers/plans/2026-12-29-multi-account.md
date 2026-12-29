# Several subscription accounts per harness: plan

Design: [`../specs/2026-12-29-multi-account-design.md`](../specs/2026-12-29-multi-account-design.md).
Task axl-5667c7f6, option A approved. No migration and no server change.

## PR 1: accounts, `axl account`, `--account`

- Start with the spike: do Claude Code and Codex write through symlinked config? Both do
  (see the design doc), so option A stands.
- `src/accounts.rs` holds:
  - the account dirs (0700) and the shared-config links;
  - `accounts.toml`;
  - name validation;
  - the `--account` flag parser;
  - account choice, with an unknown name failing and listing the known ones;
  - the launch environment (dir variable, `AXL_ACCOUNT`, credential variables stripped).
- `axl account add|list|remove|default` in `src/cli/account.rs`. `add` runs the harness's own
  login inside the dir, and `remove --yes` runs its logout first.
- `--account` on `axl codex` (app-server and TUI), and a new `axl claude` launcher.
- Docs: cli.md, configuration.md (`AXL_ACCOUNT`), and the claude-code, codex and opencode
  harness docs. Plus the man pages and the help snapshot.
- Specs: `account-add-links-and-logs-in`, `claude-launch-sets-config-dir`.

## PR 2: attribution

- `accounts::Running` (account name and config dir, from the environment) and its
  `account_ref`, used by the statusline, the Claude SDK limit stop, the Codex app-server
  adapter and the Codex rollout collector.
- The statusline and billing detection honour `CLAUDE_CONFIG_DIR` / `CODEX_HOME`.
- The Codex hooks leave `~/.axl/sessions/<pid>.account` for the bridge whenever it is
  missing or stale.
- Docs: concepts.md, cli.md, and the harness docs' rate-limit sections.
- Specs: `named-account-own-ref`, `two-named-accounts-stay-apart` (a store test pinning the
  existing store behaviour).

## PR 3: local readings and auto-switch

- Write the per-account last reading (`.<name>.limits.json`, unique temp file and rename)
  from the statusline and the Codex bridge.
- `choose_launch`: auto-switch, off by default, fresh launches only, signed-in candidates with
  known room.
- `axl account auto-switch on|off`, with the terms warning. `axl account list` shows the last
  reading.
- Docs: cli.md, plus the man page.
- Spec: `auto-switch-off-by-default-fresh-only`.

## Checks per PR

- Targeted tests, `cargo check -p axl --all-targets` and `just lint`.
- On the top of the stack: the full SQLite suite and a local Codex review.
