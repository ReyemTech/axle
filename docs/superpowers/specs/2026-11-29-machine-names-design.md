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
with sessions on agents of that host. `host_uses` is derived from `sessions`, `agents` and
`tokens`. One migration (`202611290555_machine_names`) adds what review showed is needed:
`tokens.replaced_by` and `host_aliases`, both exported by `axl move`.

**A re-login is the same machine (`replaced_by`).** `axl login` on a machine that already
has a token presents it, as a bearer on `/v1/enroll` or on the `/v1/login/poll` that
collects the new token. The server records the new token as its replacement. Ruling: record,
don't revoke. Revoking would break the harnesses still running on the old token, because a
session belongs to the token that registered it. The clash check, the Tokens page and the
rename's shared-agent test all follow `replaced_by` to the machine's newest token, so any
number of logins in a row never clash with each other.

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
token's agents were renamed away from it. A renamed-away name stays reserved while its
`merged_into` redirect exists, even after that machine's token is revoked: a new machine
under that name would otherwise land on the renamed agent and take over its identity. The
refusal says which name it now leads to. Revoked tokens free only names they use live.
`/v1/enroll` and `/v1/login/start`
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
`merged_into`. A local project the machine works in never moves. It keeps its `local_host`
(the host it was created under) and gains a folder alias `(new host, folder)`, so new
sessions under the new name find it.

**Shared agents are split, not folded.** When another live token's sessions on the agent
overlap this token's (two machines already sharing a name), the agent stays with the other
machine; only this token's sessions and the claims they hold move to the new agent.
Sequential tokens (a re-login, the old token never used after the new one starts) are the
same machine and fold.

**Owner only.** The CLI uses an owner grant with purpose `host-rename` (the `axl move`
approval page, which now says what it approves) or `AXL_ADMIN_SECRET`; that grant opens only
`POST /v1/admin/host/rename`, never export or import. The UI's **Rename host** form is a
signed-in, CSRF-checked POST. Both refuse a name another machine uses.

**Projects by the header, agents by the alias.** A bridge reads the name once, so until its
harness restarts it keeps sending the old name. `IdentityService::resolve` treats the two
halves of identity differently:
- **The project** is found with the host the bridge sends, exactly as without renames, so
  every row recorded under that name keeps finding it: the project itself, a folder alias,
  an adoption alias. Nothing has to be carried forward when the machine is renamed again,
  or when a folder is adopted in between.
- **The agent** is the only thing that follows a rename. A rename records `(token, old
  host) → new host` for every token of the machine. Every earlier alias of the machine is
  repointed to the new name, and renaming back removes the alias of that name. `resolve`
  maps the header through it to pick the agent `(project, current host, harness)`.
  *Erratum (Axle task `048a6ed5`):* the alias is per machine (the token family), not per
  token: `host_alias` reads the rows of every token of the machine, so a re-login after the
  rename still finds it.

New sessions send the new name. For a git project that changes nothing. For a local folder,
the rename's folder alias `(new host, folder)` finds the same project:
`find_local_project` follows a rename's folder alias to a project that is still local
(adoption aliases point at a git project and are handled by `local_project` as before). The
three rounds of review that carried aliases forward on each rename all came from rewriting
the header before the project lookup. Resolving the project by the original header removes
that class.

**The whole machine.** A rename covers every token of the machine (`replaced_by` family),
not only the one that asked, so agents whose bridges still run on a replaced token move
too.

**What a rename touches.** A rename folds agent ids, so every table that references an
agent, a host or a project was checked against a fold, a split, a re-login and a revoke.
See the audit in the
[plan](../plans/2026-11-29-machine-names.md#task-6-review-fixes-codex-round-2-and-the-table-audit).

## Left out

- Local project keys (`local/<host>/<folder>`) and `local_host` keep the name the folder was
  first seen under, so the Projects page says "local to" that name.
- No event is emitted for a rename; pages show it on their next load.
