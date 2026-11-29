# Machine names Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

> **Status:** built in PR #42 (`feat/axl-29a106ca-machine-names`, stacked on #41). This plan records the tasks as they were built; every box is checked.

**Goal:** Every machine has its own host name, so two Macs never become one agent. `axl install` and `axl login` name the machine. Enrollment refuses a name another machine uses. `axl host rename` (or the Tokens page) renames a machine without losing its history.

**Architecture:**
- One client resolver gives the machine's name: `AXL_HOST`, then `host` in `~/.axl/config.toml`, then the system host name.
- The server treats a token as a machine. Which tokens report which host is derived from `sessions`, `agents` and `tokens`. A re-login's new token records the one it replaced (`tokens.replaced_by`), and a rename records the machine's old names (`host_aliases`).
- A rename is the agent fold the project merge already uses (`merged_into`), run in one transaction per machine.
- The CLI's owner approval reuses #41's owner grant, with a new `host-rename` purpose that opens only the rename route.

**Tech Stack:** Rust 2024, sqlx 0.9 (SQLite and Postgres), axum 0.8, reqwest, askama.

**Spec:** [`docs/superpowers/specs/2026-11-29-machine-names-design.md`](../specs/2026-11-29-machine-names-design.md): the decisions (a machine is a token, the resolver, the clash rule, rename as a fold, shared agents, owner only) and what is left out.

## Global Constraints

- **Never change an agent's identity silently.** A config with no `host` resolves to the system host name, exactly as before. The better default is only a suggestion that install and login make and then save.
- **One migration** (`202611290555_machine_names`, same name in both dialects): `tokens.replaced_by` and `host_aliases`, both with export decisions in #41's `TABLES`, so `every_table_has_a_decision` passes. Both are seeded in the round-trip dataset.
- **Guarded store writes.** The rename runs as one transaction:
  - SQLite takes `BEGIN IMMEDIATE`.
  - Postgres takes `MERGE_LOCK` exclusive, then `TASK_LOCK`, then rows.
  - Both backends behave the same, and every store test is a `store_matrix!`.
- **History is append-only.** A rename never rewrites events, messages or receipts. Old ids resolve through `merged_into`.
- **Owner only.**
  - The CLI needs a `host-rename` or `move` grant, or the admin secret.
  - The UI rename is a signed-in, CSRF-checked POST.
  - An agent token is refused with 403.
- **The clash check leaks nothing.** `/v1/enroll` and `/v1/login/start` are unauthenticated, so the refusal names no token.
- **Same-change docs:** `docs/concepts.md`, `docs/cli.md`, `docs/configuration.md`, `docs/web-ui.md`, `docs/http-api.md`, `docs/architecture.md`.
- Conventional commits. No AI or tool attribution.

## Review Focus

1. **Upgrading an existing install.**
   - A token with no `host` keeps the system name. Login on such a machine suggests that name, not the new default.
   - Tests: Task 3 `an_existing_install_keeps_its_system_name`, `resolver_prefers_env_then_config_then_system`.
2. **Two machines with one name.**
   - Enrollment and device login refuse the name before a code is used, and a re-login that presents its own token is allowed (Task 2 `enroll_refuses_a_host_another_machine_uses_and_keeps_the_code`, `device_login_start_refuses_a_taken_host`).
   - The Tokens page warns (Task 2 `tokens_page_warns_when_two_tokens_share_a_host_and_renames_one`).
3. **A rename keeps history.**
   - The old id resolves to the new agent. The running session and the claim follow, and unread mail is still unread.
   - The agent's own sent mail does not appear as new.
   - A bridge on the old name lands on the new agent, and the old name stays reserved (Task 1 `rename_folds_agents_and_keeps_history`).
4. **Renaming back.** The original row is revived, not duplicated (Task 1 `rename_back_revives_the_old_agent`).
5. **An agent two machines already share.**
   - Only this machine's sessions and claims move (Task 1 `shared_agent_moves_only_this_machines_sessions`).
   - A re-login (sequential tokens) is one machine and folds (Task 1 `sequential_tokens_are_one_machine`).
6. **Local projects.** A local project follows its machine, and the old `(host, folder)` still resolves (Task 1 `local_project_follows_its_machine`).
7. **Grant scope.** A `host-rename` grant cannot export or import (Task 2 `admin_host_rename_is_owner_only_and_folds_the_machine`).

---

## File Structure

| Path | Responsibility |
|---|---|
| `src/store/hosts.rs` | `HostUse`, `RenamedAgent`, `HostRename`, `HOST_RECENT` (14 days), `host_taken_by`. |
| `src/store/{sqlite,postgres}/hosts.rs` | `host_uses`, `rename_host` (target lookup or revival, materialize, fold or split, acked receipts for its own mail, local projects). |
| `src/store/mod.rs`, `src/store/{sqlite,postgres}/mod.rs`, `tests/common/pausing_store.rs` | The `hosts` trait block and delegates. |
| `src/service/hosts.rs`, `src/service/mod.rs`, `src/http/mod.rs` | `HostService`: `check`, `machines`, `rename`, `machine_name`; `AppState::hosts`. |
| `src/http/enroll.rs` | The clash check on `/v1/enroll` and `/v1/login/start` (409 `host_taken`, optional bearer of the current token). |
| `src/http/admin.rs` | `GrantPurpose`, purpose-scoped grants, `require_rename_owner`, `POST /v1/admin/host/rename`. |
| `src/ui/admin.rs`, `src/ui/actions.rs`, `src/ui/mod.rs`, `templates/tokens.html` | Hosts per token, the same-host warning, the **Rename host** form and route. |
| `src/ui/move_grant.rs`, `templates/move_grant.html` | The approval page names what it approves (move or host rename). |
| `src/client/config.rs`, `src/client/api.rs`, `src/client/mod.rs` | `ClientConfig::host`, `resolve_host`, `HostSource`, `host_from_process`, `ClientError::HostTaken`; `enroll`/`login_start` send the current token. |
| `src/bridge/mod.rs` | The bridge uses `resolve_host`; `default_hostname` (macOS `scutil --get LocalHostName`), `is_generic_host`. |
| `src/cli/login.rs`, `src/cli/install.rs`, `src/main.rs` | `--host`, `--yes`, the name prompt, asking again on `host_taken`; local mode names and saves the machine. |
| `src/cli/host.rs`, `src/cli/mod.rs` | `axl host show`, `axl host rename` (owner grant or `AXL_ADMIN_SECRET`, then saves the name). |
| `src/cli/status.rs`, `src/cli/move_cmd.rs` | The `host` status line with the rename suggestion; `axl move` labels its grant request with the resolved name. |
| `tests/store_hosts.rs`, `tests/http_hosts.rs`, `tests/cli_hosts.rs`, `tests/ui/machines.rs` | Store, HTTP, CLI and UI tests. |

---

### Task 1: The hosts store area

**Files:**
- Create: `src/store/hosts.rs`, `src/store/sqlite/hosts.rs`, `src/store/postgres/hosts.rs`, `src/service/hosts.rs`, `tests/store_hosts.rs`
- Modify: `src/store/mod.rs` (trait block `host_uses`, `rename_host`), `src/store/{sqlite,postgres}/mod.rs` (delegates), `tests/common/pausing_store.rs`, `src/service/mod.rs`

- [x] `host_uses(since)`:
  - Per `(host, token)` for live agents and unrevoked tokens with a session since `since`.
  - Plus every name a token's agents were renamed away from (`f.host <> target.host`), whenever that was.
- [x] `rename_host(token, to)`, the sources: live agents with a session of `token` and another host. Each is `shared` when another live token's sessions on it overlap this token's.
- [x] Target `(project, to, harness)`:
  - created, with its cursor at the newest message, when it does not exist;
  - revived when it was folded into the source (renaming back);
  - otherwise the agent it was folded into.
- [x] Materialize due mail for both agents, then fold or split:
  - Fold: `merged_into`, sessions, task owner and creator, the folded cursor.
  - Split: only this token's sessions, and the claims those sessions hold.
- [x] After a fold, give the target acked receipts for its own sent mail (`ack_own_mail`).
- [x] A local project of the old host with no agent left there moves `local_host` to the new name. An alias keeps the old `(host, folder)` working.
- [x] Postgres: `MERGE_LOCK` exclusive, then `TASK_LOCK`, then `FOR UPDATE` on the agent rows.
- [x] `HostService::check` (refusal text without token labels), `machines`, `rename` (sanitize, check, rename).
- [x] Tests (`store_matrix!`, both backends):
  - `host_uses_reports_each_token_and_skips_revoked`
  - `rename_folds_agents_and_keeps_history`
  - `rename_back_revives_the_old_agent`
  - `rename_to_a_name_in_use_is_refused`
  - `shared_agent_moves_only_this_machines_sessions`
  - `sequential_tokens_are_one_machine`
  - `local_project_follows_its_machine`
- [x] Commit: `feat(store): report which token uses which host and rename a machine's agents`.

### Task 2: The server: clash check, owner rename, Tokens page

**Files:**
- Create: `tests/http_hosts.rs`, `tests/ui/machines.rs`
- Modify: `src/http/enroll.rs`, `src/http/admin.rs`, `src/http/mod.rs`, `src/ui/admin.rs`, `src/ui/actions.rs`, `src/ui/mod.rs`, `src/ui/move_grant.rs`, `templates/tokens.html`, `templates/move_grant.html`, `tests/ui/main.rs`

- [x] `/v1/enroll` and `/v1/login/start` run `host_refusal`, which returns 409 `{"error":"host_taken","detail":…}`.
  - It runs before the code is consumed or a device login is created.
  - An `Authorization: Bearer` that verifies excuses that token's own use of the name.
  - An empty host (an older client) is not checked.
- [x] Owner grants carry a `GrantPurpose`:
  - `grant/start` accepts `purpose: "host-rename"`.
  - `require_owner` (export, import, info) accepts only `move` grants.
  - `require_rename_owner` accepts `host-rename` or `move` grants, or the admin secret.
- [x] `POST /v1/admin/host/rename {"token","host"}` returns 200 `{host, agents, shared, local_projects}`, 409 `host_taken`, 404 for a token that is not live, or 400 `invalid_host`.
- [x] Tokens page:
  - each token's hosts with when they were last seen;
  - **Same host name:** with the other token's label;
  - a **Rename host** form, posting to `POST /ui/tokens/{id}/rename-host` (CSRF via middleware; 409 or 422 with the reason).
- [x] The approval page title and text say whether it approves a move or a host rename.
- [x] Tests:
  - `enroll_refuses_a_host_another_machine_uses_and_keeps_the_code`
  - `device_login_start_refuses_a_taken_host`
  - `admin_host_rename_is_owner_only_and_folds_the_machine` (agent token 403; a rename grant cannot reach `/v1/admin/info`; a clash is 409; the secret works; an unknown token is 404)
  - `tokens_page_warns_when_two_tokens_share_a_host_and_renames_one` (no CSRF: 403; a rename clears the warning; a clash is 409)
- [x] Commit: `feat(http): refuse a host another machine uses and rename machines as the owner`.

### Task 3: The client: resolver, install and login, `axl host`, status

**Files:**
- Create: `src/cli/host.rs`, `tests/cli_hosts.rs`
- Modify: `src/client/config.rs`, `src/client/api.rs`, `src/client/mod.rs`, `src/bridge/mod.rs`, `src/cli/login.rs`, `src/cli/install.rs`, `src/cli/status.rs`, `src/cli/move_cmd.rs`, `src/cli/mod.rs`, `src/main.rs`, `tests/cli_login.rs`, `tests/cli_onboarding.rs`, `tests/cli_move.rs`

- [x] `ClientConfig::host`, `resolve_host(env, dir) -> (name, HostSource)` and `host_from_process`. The bridge, `axl project pin --show`, `axl move` and `axl status` use it.
- [x] `default_hostname`: macOS `scutil --get LocalHostName`, else the short host name. `is_generic_host` covers `Mac`, `MacBook-Pro(-N)`, `localhost` and similar.
- [x] `suggested_host`:
  - `AXL_HOST` or the configured `host`;
  - else, for a machine that already has a token, the system name;
  - else `default_hostname`.
- [x] `login_with_prompt`:
  - `--host`, or ask with the suggestion (empty takes it); `--yes` asks nothing.
  - Send the current token only to the server it belongs to.
  - On `HostTaken`, ask for another name (up to 5 tries), or fail naming `--host`.
  - Save `host`.
  - A switch that keeps an accepted token (#41) saves the machine's name too.
- [x] `axl install --host`: login gets `--host` and `--yes`, and the prompt when interactive. Local mode names the token `<host> (local)` and saves `host`. A `--host` that differs from an existing connection points at `axl host rename`.
- [x] `axl host show`. `axl host rename <name> [--no-browser]`:
  - Get an owner credential: `AXL_ADMIN_SECRET`, or a `host-rename` grant through the approval page.
  - Call `POST /v1/admin/host/rename` with this machine's token.
  - Save `host`, and print the restart note.
  - Without a token, only save the name.
- [x] `axl status`: a `host` line with its source, and a rename suggestion (not a failure) for generic names.
- [x] Tests:
  - `resolver_prefers_env_then_config_then_system`
  - `an_existing_install_keeps_its_system_name`
  - `generic_names_are_recognised`
  - `login_with_host_saves_it`
  - `login_asks_again_when_another_machine_has_the_name`
  - `login_without_a_terminal_fails_on_a_taken_name`
  - `host_rename_folds_this_machines_agents_and_saves_the_name` (a clash first: nothing changes)
  - `host_rename_with_the_browser_grant`
  - `host_rename_without_a_token_only_saves_the_name`
  - `the_bridge_uses_the_same_resolver`
  - Existing login and onboarding tests updated: a fresh machine gets and saves `default_hostname`, and an interactive install asks the name third.
- [x] Commit: `feat(cli): name each machine, ask at install and login, and add axl host rename`.

### Task 4: Docs

**Files:**
- Create: `docs/superpowers/specs/2026-11-29-machine-names-design.md`, this plan
- Modify: `docs/concepts.md` (host, a machine is a token, rename), `docs/cli.md` (`axl host`, machine names, the `--host`/`--yes` flags, the status line, client files), `docs/configuration.md` (`AXL_HOST`, `host`), `docs/web-ui.md` (hosts, the warning, **Rename host**, the approval page), `docs/http-api.md` (the 409 at enrollment, the grant purpose, the rename route), `docs/architecture.md` (the `hosts` area)

- [x] Commit: `docs: describe machine names, the clash check and axl host rename`.

### Task 5: Review fixes (CI, Codex round 1)

**Files:**
- Create: `migrations/{sqlite,postgres}/202611290555_machine_names.sql`
- Modify:
  - `src/store/hosts.rs` (`renamed_to`, `machine_of`)
  - `src/store/{sqlite,postgres}/hosts.rs` (`record_aliases`, `host_alias`, `replace_token`, reservation without the revoked filter, `replaced_by` in the shared test)
  - `src/store/{sqlite,postgres}/projects.rs` (`find_local_project` follows a rename's alias)
  - `src/store/{sqlite,postgres}/auth.rs`, `src/domain.rs` (`TokenInfo::replaced_by`)
  - `src/store/archive.rs`, `src/store/mod.rs`, `src/store/{sqlite,postgres}/mod.rs`, `tests/common/pausing_store.rs`
  - `src/service/identity.rs` (map the host through the alias), `src/service/hosts.rs` (machines by newest token; the reserved-name message; `replaced`)
  - `src/http/enroll.rs` (record the replacement on enroll and poll), `src/client/api.rs`, `src/cli/login.rs` (send the current token on poll)
  - `tests/store_archive.rs` (seed both)
  - `docs/superpowers/specs/2026-11-29-move-design.md` (the table list)

- [x] CI: `cargo fmt` (an assertion line in `tests/ui_connect.rs`).
- [x] P1, a split breaks running sessions:
  - `host_aliases` maps the machine's old host to the new one in `IdentityService::resolve`.
  - Test: `shared_agent_moves_only_this_machines_sessions` makes the next tool call of the running session with the old header, plus a new session.
- [x] P1, an unadopted git remote after a rename:
  - The alias as above, plus `find_local_project` follows the folder alias to a still-local project.
  - Test: `local_project_with_an_unadopted_remote_survives_a_rename`.
- [x] P2, re-logins clash with themselves:
  - Ruling: record `replaced_by`, don't revoke, since running bridges hold sessions of the old token.
  - The clash check and the Tokens page group tokens by machine.
  - Test: `logging_in_again_on_the_same_machine_never_clashes_with_itself`, three logins in a row with live sessions on each.
- [x] P2, a revoked renamed machine releases its old name:
  - The reservation no longer filters revoked tokens.
  - The refusal names the redirect.
  - Test: `a_renamed_away_name_stays_reserved_after_revoke`.
- [x] P1, the missing plan: this file, linked from the design note.
- [x] Commits: `style: format the approval page title assertion`; `fix(hosts): keep running sessions, re-logins and renamed names working after a rename`.

### Task 6: Review fixes (Codex round 2) and the table audit

**Files:**
- Modify: `src/store/{sqlite,postgres}/hosts.rs` (`machine_family`, family-wide sources and split, `alias_local_project`, delegations, `eligible_host`, `task_workspaces`), `tests/store_hosts.rs`

- [x] P1, a split in a local folder:
  - The split now writes a folder alias `(new host, folder)` for the local project that stays on the old host.
  - `find_local_project` follows that alias for both the local key and an unadopted remote.
  - Test: `split_in_a_local_folder_keeps_running_sessions` (local key, unadopted remote, after restart, the other machine untouched).
- [x] P2, the rename covered only the current token:
  - The sources, the split and the aliases now cover the machine's whole token family (`machine_family`: the newest token by `replaced_by`, and every token it replaced).
  - Test: `rename_after_a_relogin_moves_the_whole_machine` (two projects, renamed before any harness restarts).
- [x] P2, delegations were left on the retired agent:
  - A fold moves all of the agent's delegations; a split moves those of the moved sessions.
  - Test: `delegations_follow_the_rename` (`list_delegations` by agent).
- [x] The audit below, of every table that references an agent, a host or a project. It also brought in `tasks.eligible_host` and `task_workspaces.host`.

| Table (columns) | Fold | Split | Re-login | Revoke |
|---|---|---|---|---|
| `agents` (`host`, `merged_into`) | old row `merged_into` the target (created, or revived when renaming back) | old row stays live for the other machine; the target is created | n/a | n/a |
| `sessions` (`agent_id`, `token_id`) | all move | only the machine's tokens' sessions move | the replaced tokens' sessions are this machine's (`replaced_by` family) | unchanged |
| `tasks` (`owner_agent_id`, `created_by_agent_id`) | both move | owner moves for claims held by moved sessions; creator stays | family | unchanged |
| `tasks` (`eligible_host`) | open tasks follow, once no live agent has the old name | unchanged (the other machine keeps it) | n/a | n/a |
| `task_workspaces` (`host`) | the target's tasks follow | the target's tasks follow | n/a | n/a |
| `delegations` (`agent_id`) | all move | only the moved sessions' | family | unchanged |
| `agent_cursors` | folded cursor dropped after due mail is materialized | target starts at the newest message; the old agent keeps its own | n/a | n/a |
| `message_recipients` (`recipient_agent_id`) | history kept; reads resolve `merged_into`; own sent mail acked for the target | history stays with the old agent; session rows follow their session | n/a | n/a |
| `usage_records`, `wake_attempts`, `task_events` (agent ids) | history kept, reads resolve `merged_into` | history stays with the old agent | n/a | n/a |
| `session_tools` | keyed by session: unaffected | unaffected | unaffected | unaffected |
| `projects` (`local_host`) | never moves (Task 8); folder alias `(new host, folder)` | same | n/a | n/a |
| `project_aliases` | a rename adds `(new host, folder)`; older rows (other names, adoptions) are read with the bridge's original header, unchanged | same | n/a | n/a |
| `host_aliases` | every family token: old host → new | every family token: old host → new | family tokens covered | kept |
| `tokens` (`replaced_by`) | n/a | n/a | recorded on enroll and poll | a renamed-away name stays reserved |
| `runners` (`host`) | no writer yet (headless runs are not built) | same | same | same |

### Task 7: Chained renames (Codex round 3)

> Superseded in part by Task 8: projects are now found with the bridge's original header, so the carry-forward rule below shrank to one folder alias under the new name. The test stayed and grew.

**Files:**
- Modify: `src/store/{sqlite,postgres}/hosts.rs` (`follow_local_project` replaces the fold-only move and the split-only alias), `tests/store_hosts.rs`

**The rule:** an alias always points at the machine's current name.
- Host aliases: on `old → new`, every host alias of every token of the machine is repointed to `new`, then `old → new` is added. An alias of `new` itself is removed (renaming back).
- Local projects: every local project an agent of the machine works in is checked, whatever host it sits under now. That can be the old name, an earlier one, or another machine's name after a split. The project matches by its physical `local_host` and through folder aliases.
  - Under `new` already: nothing to add, and a folder alias of `new` for it is dropped as redundant.
  - No live agent uses its host: it moves to `new`, with a folder alias for that host.
  - Its host is still in use (the other machine of a split): a folder alias `(new, folder)`.

- [x] P1 `Ln94`: a split `A → B`, then `B → C`, broke local projects. The second rename only handled projects whose `local_host` was `B`.
- [x] Test: `chained_renames_keep_every_running_session` (`store_matrix!`, table-driven).
  - Sequences: `A→B→C`, `A→B→A`, `A→B→C→A`, a split `A→B` then `B→C`, and a split `A→B→C→D`.
  - Each runs at three places: a local folder, a git project, and a local folder with an unadopted remote.
  - After every step it asserts that:
    - a fresh session under the current name lands on the same project, under the new host;
    - every running session from every earlier step, with its original header, resolves to that same agent and project;
    - in the splits, the other machine keeps its name, agents and projects.
  - Checked against the previous code: it fails there at "split A-B then B-C step 1 LocalFolder".

### Task 8: Find projects by the original header (Codex round 4)

**Files:**
- Modify: `src/service/identity.rs`, `src/store/{sqlite,postgres}/hosts.rs`, `src/store/hosts.rs`, `tests/store_hosts.rs`

- [x] P1 `LuFM`: a bridge started without a remote, its folder adopted, then the host renamed. The session broke because `resolve` looked the project up under the new name, while the adoption alias was under the old one. All four identity P1s so far share that cause: the header was rewritten before the project lookup.
- [x] The fix in `resolve`: the project uses the bridge's original host header. Only the agent host goes through `host_aliases`.
- [x] Removed as dead: `move_local_project` and `movable_local!` (moving `local_host` on a fold) in both backends, plus `follow_local_project`'s move, previous-host alias and redundant-alias drop. Running bridges no longer need projects carried forward. `follow_local_project` now only adds the folder alias `(new host, folder)`, which new sessions under the new name use.
- [x] Test: `chained_renames_keep_every_running_session` has a fourth place, a local folder adopted after its first bridge started (in the shared runs, both machines' bridges). It also has two sequences with an adoption between renames: rename, adopt, rename; and a split, adopt, rename, rename. A folder with a remote runs both its local-key and its git-key sessions. Against the previous code the test fails at "Adopted session started as A-abc (local/A-abc/app) stopped resolving: session … already belongs to another agent".

## Merge order

1. **#41** (`axl move`) merges first. #42 is stacked on it (gh stack #43) and was rebased onto #41's head with `git rebase --onto origin/feat/axl-204d4579-move <old #41 head>`, replaying only these commits.
2. #42 touches #41's code in three places, each resolved on rebase:
   - `src/cli/login.rs`: the token-keeping switch now saves `host`.
   - `src/http/admin.rs`: grants gained a purpose.
   - `docs/cli.md` and `docs/web-ui.md`.
3. Task 5 added `host_aliases` and `tokens.replaced_by`. Their decisions are in `TABLES` and in the move design's table list.

## Verification

- `cargo fmt --check`
- `cargo clippy --all-targets --features pg-tests -- -D warnings`
- `cargo test --test store_hosts --test http_hosts --test cli_hosts --test ui --test cli_login --test cli_onboarding --test cli_move --test http_admin --test store_archive` (and with `--features pg-tests`)
- Full `AXL_TEST_PG_URL=… cargo test --features pg-tests` before each push.
