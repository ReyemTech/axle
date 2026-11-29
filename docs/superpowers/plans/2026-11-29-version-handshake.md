# Version handshake and `axl upgrade` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The server advertises its version and the oldest client it accepts; clients send
theirs; old clients are told (or, below the minimum, made) to run `axl upgrade`, which knows
how this machine installed `axl`.

**Spec:** [`docs/superpowers/specs/2026-11-29-version-handshake-design.md`](../specs/2026-11-29-version-handshake-design.md).

## Global Constraints

- No store change, no migration.
- Hooks and the bridge stay fail-open; neither writes a notice to stdout.
- Requests without `X-Axl-Client-Version` are never rejected.
- Conventional commits, no attribution. Docs in the same change.

## Tasks

### Task 1: `src/version.rs`

- [x] Unit tests first: parse (`1.2.3`, `v1.2.3`, `1.2.3-rc.1`, `1.2.3+b`, garbage), ordering
  (pre-release below release), `check` for same / client older / client newer / too old /
  unparseable, `MIN_CLIENT <= VERSION`, header constants, `ServerVersions::from_headers`.
- [x] `Version`, `Compat`, `check`, `ServerVersions`, `client_headers()`, the notice and
  upgrade-required texts.

### Task 2: server

- [x] Integration tests (`tests/http_version.rs`): `/healthz`, `/readyz`, `/v1/whoami`,
  `/mcp`, `/ui` carry both headers; probe bodies stay `ok`; `whoami` returns `min_client`;
  a client below `MIN_CLIENT` gets 426 `client_too_old` on `/v1` (authenticated and enroll)
  and `/mcp`, even without a token; current, newer, missing and garbage versions pass.
- [x] `http::version_headers` (outer layer on the whole router) and
  `http::require_compatible_client` (on `/v1` and `/mcp`, outside the token check).

### Task 3: clients send their version

- [x] `default_headers(version::client_headers())` on every `reqwest` client in `client/api.rs`,
  `cli/host.rs`, `cli/move_cmd.rs`, `bridge/mod.rs`, `bridge/wake.rs`, `hook/mod.rs`,
  `usage/collect.rs`; the bridge's `/mcp` identity headers.
- [x] Test: a fake server records `X-Axl-Client-Version` from the bridge's register.

### Task 4: CLI notice and 426

- [x] `cli::upgrade::preflight(url)`: probe `/healthz`, return a notice or a too-old error.
  Integration tests with a fake server for each case, plus unreachable → silent.
- [x] `main.rs` runs it before the interactive commands; notices go to stderr.
- [x] `Api` maps 426 to `ClientError::TooOld` naming `axl upgrade`.

### Task 5: bridge and hook

- [x] Bridge test: a fake server answering 426 everywhere → tool calls return
  `axle unavailable: …axl upgrade…`, exit 0, nothing extra on stdout.
- [x] Bridge: track `too_old` from presence responses and a `/healthz` probe after a failed
  `/mcp` connect; `upstream()` returns that reason.
- [x] Hook test: 426 from the server → exit 0, one stderr line naming `axl upgrade`.
- [x] Hook: map 426 in `get_or_missing` / `post_json`.

### Task 6: `axl upgrade`

- [x] Unit tests for `detect(exe, env, fs)`: Homebrew Cellar paths (both prefixes, Linuxbrew),
  dist receipt, cargo `.crates.toml` / `.crates2.json`, CARGO_HOME override, unknown.
- [x] `cli::upgrade::run`: print method and command, prompt (or `--yes`), run, then the
  service and session reminder. Tests with a fake runner: `--yes` runs, "no" does not,
  unknown never runs, non-interactive without `--yes` only prints, service reminder only when
  the service is installed.
- [x] `Command::Upgrade { yes }` in `main.rs`.

### Task 7: docs

- [x] `docs/cli.md` (`axl upgrade`, version notices), `docs/http-api.md` (headers, 426),
  `docs/configuration.md` (no setting; where `MIN_CLIENT` lives), `docs/architecture.md`
  (`src/version.rs`), `docs/troubleshooting.md` (client too old).

### Task 8: verify and ship

- [x] `cargo fmt --check`, clippy with `pg-tests`, the full test run against Postgres on
  `localhost:55435`.
- [x] Rebase on `origin/main`, push, PR, `@codex review`.
