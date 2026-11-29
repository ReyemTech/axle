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

**Running bridges (`host_aliases`).** A bridge reads the name once, so until its harness
restarts it keeps sending the old name. A rename records `(token, old host) → new host`,
and every earlier alias of that token points at the new name too; renaming back removes the
alias. `IdentityService::resolve` maps the header through the alias before it looks
anything up, so every tool call of a running session resolves to the renamed agent. This
covers a fold, a split (whose old agent stays live for the other machine, so the fold alone
cannot redirect), and a local project whose folder gained an unadopted git remote.
`find_local_project` also follows a rename's folder alias to a project that is still local,
so that lookup survives the rename even without the token's alias. Adoption aliases point
at a git project and are ignored there.

**Aliases always point at the current name.** Renames chain: A → B → C, or back to A, or a
split followed by more renames. Each rename repoints all of the machine's host aliases to
the new name. Every local project an agent of the machine works in is then made findable
under that name, whatever host it sits under now (`follow_local_project`):
- already there: nothing to add;
- nobody else uses its host: it moves there, with a folder alias for its previous host;
- otherwise (the other machine of a split): a folder alias.

So the current name always finds the project. The machine's earlier names reach it too,
through the token's host alias.

**The whole machine.** A rename covers every token of the machine (`replaced_by` family),
not only the one that asked, so agents whose bridges still run on a replaced token move
too.

**What a rename touches.** A rename folds agent ids, so every table that references an
agent, a host or a project was checked against a fold, a split, a re-login and a revoke.
See the audit in the
[plan](../plans/2026-11-29-machine-names.md#task-6-review-fixes-codex-round-2-and-the-table-audit).

## Left out

- Local project keys (`local/<host>/<folder>`) keep their text; only the machine moves.
- No event is emitted for a rename; pages show it on their next load.
