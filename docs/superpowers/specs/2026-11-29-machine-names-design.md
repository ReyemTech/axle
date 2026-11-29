# Machine names

Status: built (Axle task `01a2255f`, approved by the owner on 2026-11-29). Plan:
[`docs/superpowers/plans/2026-11-29-machine-names.md`](../plans/2026-11-29-machine-names.md).

## Problem

An agent is `<project>/<host>/<harness>`, and the host was `gethostname()` cut at the first
`.`. On macOS that is often `Mac` on every Mac, so two Macs became one agent: one inbox,
one set of claims and leases, each machine renewing and acking the other's work.

## Decisions

**A machine is a token.** Each enrollment (`axl login`, `axl install`, local mode) mints one
token for the machine that asked; the CLI keeps it in `~/.axl/token`; every session records
the token that registered it (`sessions.token_id`). So "this machine's agents" are the live
agents with a session of this token, and "two machines with one name" are two live tokens
with sessions on agents of that host. No new table: `host_uses` is derived from `sessions`,
`agents` and `tokens`, which the archive already covers.

**One resolver.** `client::resolve_host`: `AXL_HOST`, then `host` in `~/.axl/config.toml`,
then the system host name up to the first `.`, sanitized as before. The bridge (once, at
start), `axl project pin --show`, `axl move` and `axl status` use it. The hooks never send a
host (they find the bridge's session in its session file), so they follow the bridge.

**No silent identity change.** The better default (`scutil --get LocalHostName` on macOS,
else the short host name) is only a suggestion that `axl install` and `axl login` make and
save. The resolver's last step stays the old value, so an install from before this change
(a token, no `host`) keeps its agents until the owner renames; login on such a machine
suggests its current name. `axl status` points generic names (`Mac`, `MacBook-Pro`, …) at
`axl host rename`, as a suggestion, not a failure.

**Clash check.** A host is taken for a machine when another live token has a session on a
live agent with that host heard from in the last 14 days (`HOST_RECENT`), or when another
token's agents were renamed away from it (the old label resolves to them forever, so the
name stays reserved). Revoked tokens free their names. `/v1/enroll` and `/v1/login/start`
check before anything is used (a code survives a refusal) and answer 409 `host_taken`; a
re-login sends its current token as a bearer so its own use does not count. These endpoints
are unauthenticated, so the refusal names no token; the Tokens page does. The check and a
later rename are not one transaction with enrollment: a race can still produce a clash,
which the Tokens page then shows.

**Rename = the agent fold.** `Store::rename_host(token, to)` runs in one transaction (SQLite:
the write lock up front; Postgres: `MERGE_LOCK` exclusive, then `TASK_LOCK`, then rows). For
each live agent of the token with another host, the target is `(project, to, harness)`:
created when missing (cursor at the newest message, like a new agent), revived when it is
an earlier name of this agent (renaming back), or the agent it was folded into. Due mail is
materialized for both, then the merge's fold runs: `merged_into`, sessions, task owner and
creator, the folded cursor. The renamed agent's own sent mail gets acked receipts for the
target, since a rename is one agent and the inbox would otherwise list its own messages.
History (events, messages, receipts) keeps the old ids, which resolve through
`merged_into`. A local project of the old host follows when no agent is left there: its
`local_host` becomes the new name and an alias keeps the old `(host, folder)` resolving.

**Shared agents are split, not folded.** When another live token's sessions on the agent
overlap this token's (two machines already sharing a name), the agent stays with the other
machine; only this token's sessions and the claims they hold move to the new agent.
Sequential tokens (a re-login, the old token never used after the new one starts) are the
same machine and fold.

**Owner only.** The CLI uses an owner grant with purpose `host-rename` (the `axl move`
approval page, which now says what it approves) or `AXL_ADMIN_SECRET`; that grant opens only
`POST /v1/admin/host/rename`, never export or import. The UI's **Rename host** form is a
signed-in, CSRF-checked POST. Both refuse a name another machine uses.

**Running bridges.** A bridge reads the name once. After a rename its session already
belongs to the new agent, and a re-registration under the old name resolves to it through
the fold, so nothing is lost; the harnesses need a restart to send the new name.

## Left out

- Task `workspace.host` values already recorded keep the old name until the next report.
- Local project keys (`local/<host>/<folder>`) keep their text; only the machine moves.
- No event is emitted for a rename; pages show it on their next load.
