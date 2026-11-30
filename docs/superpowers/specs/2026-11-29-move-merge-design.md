# `axl move --merge`: import into a server that already holds data

Status: approved by the owner (Axle task `axl-77d13bc1`), built in
`feat/axl-77d13bc1-move-merge`, stacked on the file reservations PR (#52). Implementation
plan: [`docs/superpowers/plans/2026-11-29-move-merge.md`](../plans/2026-11-29-move-merge.md).
Extends [`axl move`](2026-11-29-move-design.md).

## Why

`axl move` refuses a target that holds rows. The owner moved their local server to a real
server that already held a little data (1 project, 1 agent, 1 session, its cursors, 3
settings with 3 setting events, 97 usage records with their allocations) and the move was
refused. Ids are UUIDv7, so ids never collide between two servers; natural keys (a project's
`key`, a token's hash, an agent's project, host and harness) and integer sequence numbers
(`messages.seq`, `setting_events.seq`) do.

## The approved design

- `axl move --merge [--dry-run]` imports into a target that already holds data. Without
  `--merge` a non-empty target is still refused, and the error now suggests `--merge` (and
  `--merge --dry-run` to preview). In interactive mode, when the target is not empty, the
  CLI offers the merge: it shows the dry-run summary first, then asks to confirm.
- **Match on natural keys and remap.** A source row whose natural key matches a target row is
  the same thing: it is not inserted, and its id is rewritten to the target's id in every
  reference of every later row. Unmatched rows import with their own id.
- **Sequence numbers.** `messages.seq` and `setting_events.seq` are shifted past the
  target's highest; `agent_cursors.acked_seq` moves by the messages offset; for a cursor on
  both sides the higher one wins. The outbox counter (and SQLite's `sqlite_sequence`) moves
  past the new maximum, as a fresh import already does.
- **Settings.** When both sides set the same `(scope, key)`, the newer `updated_at` wins.
  History is append-only, so the merge records its decision as a `setting_events` row.
- **Everything else** (tasks, events, messages, usage, delegations, reservations, …) imports
  as it is, with remapped references.
- **One transaction.** All or nothing.
- **Dry run** is the same import, rolled back instead of committed, so it cannot drift from
  the real path. It reports the remaps, the settings that would be overwritten, the seq
  offsets and the row counts, and writes nothing.
- **Wire format.** `POST /v1/admin/import?merge=true[&dry_run=true]`. The archive format is
  unchanged (`format_version` stays 1). `/v1/admin/info` lists `import_modes`
  (`["fresh","merge"]`); the CLI refuses `--merge` against a target that does not list
  `merge`, so an older server can never silently run a plain import (or commit a "dry run").

## Natural keys: every UNIQUE constraint

Every unique constraint in both schemas, and what a merge does when a source row hits it.
"Fold" means: the source row is dropped and its id is remapped to the target row's id.

| Table | Unique key | On a match |
|---|---|---|
| `projects` | `key`; `(local_host, local_folder)` when `local_folder` is set | **Fold.** The key is also looked up in the target's `project_aliases` (a renamed or adopted project keeps resolving its old key), and a target project folded into another (`merged_into`) resolves to the project it was folded into. |
| `tokens` | `hash` | **Fold.** The target's row (label, revocation) is kept. |
| `host_aliases` | `(token_id, host)` after the token remap | The target's alias is kept (its `to_host` is what that machine is called there). |
| `agents` | `(project_id, host, harness)` after the project remap, NULL project equal to NULL | **Fold.** |
| `agent_cursors` | `(agent_id, project_id)` after both remaps | The higher `acked_seq` (the source's after its shift) wins. |
| `settings` | `(scope, key)` after the project remap of `scope` | Newer `updated_at` wins; a `setting_events` row records the decision. Equal values: nothing changes. |
| `project_wake_settings`, `project_delivery`, `server_settings` | the project (or the single row) | Newer `updated_at` wins (the whole row). These keep no history. |
| `usage_records` | `(harness, dedupe_key)` | **Fold**: the same usage line reported to both servers. The source's allocations of a folded record are dropped (the target's allocation stands, so its cost is not counted twice). |
| `usage_allocations` | `(usage_id, task_id)` | Dropped with their folded usage record (above). |
| `delivery_signals` | `(project_id, delivery_id)` when `delivery_id` is set | **Fold** (`task_stages.signal_id` follows). |
| `delivery_versions` | `(project_id, version)` | The target's row is kept. |
| `task_prs` | `(repo, number)`; `url` | The target's link is kept: the PR is already tracked by a target task. The source task keeps everything else. |
| `messages` | `seq` (`id` is a UUID) | Shifted (below). |
| `setting_events` | `seq` | Shifted (below). |
| every other table | a UUID primary key, or a key made of UUIDs that only the source has | Imported as is. |

Not exported, so no merge rule: `enrollments` (`secret_hash`, `user_code_hash`),
`delivery_hooks` (`hook_id`), `github_cache`, `github_health`.

### Remapping references

The remap is one map from source id to target id, filled as matched rows arrive (the archive
is in dependency order, so a row's references come before it). Every UUID-typed column of
every later row goes through it, and so do two other places ids live:

- text columns whose whole value is a remapped id: `settings.scope` and
  `setting_events.scope` hold a project id as text;
- JSON columns, where any string equal to a remapped id is rewritten: `tasks.request_chain`
  and `runners.projects` hold project ids, `task_events.payload` may hold any id.

Because UUIDv7 ids never repeat across tables or servers, a value equal to a remapped id can
only be that id.

A match on a **retired** target row resolves to its survivor first: a project or agent with
`merged_into` set (a fold, or an agent kept under its old name by a host rename) remaps to the
row it was folded into, the one the target's own reads resolve to (review round 1 on #53).

A remap can be decided **after** a row that refers to it is in: `task_stages` is imported
before `delivery_signals`, and self-references point at rows of their own table. Every
reference is listed in `merge::REFERENCES` (table, column, the tables it may name, column or
JSON); after the rows are in, each remap is applied with an UPDATE to every column reference
to a remappable table imported at the same point or later (`late_references`).
`every_reference_is_inventoried` fails when a UUID column of an exported table is neither a
row's own `id`, listed in `REFERENCES`, nor in `NOT_REFERENCES`, when a foreign key in either
schema is not listed, or when a JSON reference names a remappable table imported after it. Self-references (`projects.merged_into`, `agents.merged_into`,
`tokens.replaced_by`, the task references) are set after every row is in, through the same
map, so a row may point at a later row that folds.

### Host aliases (review round 4 on #53)

After a host rename the target keeps each old name of the machine's token as an alias
(`host_aliases`, what `Store::host_alias` and identity resolution read), so a bridge still
sending `mac` resolves to `macbook`. An imported agent that matched nothing is checked against
these once every row is in (`settle_hosts`): when every token of its sessions maps its host to
the same other name, it takes that name. With no agent of that name in its project it is
simply renamed; otherwise it is folded into that agent exactly as a host rename folds one: both
agents' due mail becomes receipts, then the store's own `fold_agent` (extracted from
`rename_host` and shared by both) sets `merged_into`, moves sessions, delegations,
reservations and task ownership, drops its cursor and acks its own mail. The dropped cursors are
reported in `removed` and the pre-COMMIT count check is `before + imported + added - removed`.
**Follow-up `axl-e1efcd32` (review round 5 on #53).** The rule now covers every agent and both
sides, through the code `rename_host` itself runs (its per-agent step is extracted into
`rename_agent` and `retarget_eligible_host` in `src/store/{sqlite,postgres}/hosts.rs`, shared
by `rename_host` and the merge):

- **Aliases the merge adds.** When the source renamed a machine the target also has, the
  merge imports its alias `old → new`; every live agent named `old` with sessions of that
  token (the target's own, or one an imported agent matched) then moves as a rename on the
  target would move it: `rename_agent` finds, revives or creates the agent named `new` and
  folds the old one into it, so the target's running sessions resolve without a mismatch.
  Reported as `target agent old → new (alias from source)`.
- **Host eligibility.** Whenever an agent's old name leaves (an in-place rename, a fold, a
  whole-agent move), open tasks that asked for the old host ask for the new one, with the
  same guard `rename_host` uses (no live agent left under the old name).
- **Tokens that disagree.** An agent whose tokens give it different names is split, as a
  rename splits an agent shared by two machines: each group of tokens that names it
  differently has its sessions, claims, delegations and reservations moved to the agent of
  that name (`rename_agent` with `shared`); the rest stay. Reported as `split: the sessions
  of k of its n tokens → new`.

**Order-independent** (review round 1 on #55). Every token group's destination is planned
before anything moves, from the aliases (which settling never changes) and the sessions as
imported. An agent that any group moves to is never folded away: only the sessions leaving it
move, so its row stays live. With overlapping aliases (machine A `mac → macbook`, machine B
`macbook → desktop`), A ends on a live `macbook` and B on `desktop` whichever is settled
first, and a task that asked for `mac` asks for `macbook`, the name A's bridge resolves to.

**Host eligibility per project** (review round 2 on #55). A merge can rename two machines
that shared an old name to different names in different projects (A `mac → macbook` in one,
B `mac → desktop` in another). So the merge does not retarget eligibility as each agent
moves; once every move is done it retargets per task (review round 3 on #55): a task runs in
its own project and in those of `task_projects`, and any of them may claim it, so it takes
the new name when every one of its projects that moved the old name moved it to one and the
same name, guarded by no live agent of the old name in any of its projects. If they disagree
it keeps the old name. A host rename (`rename_host`) still retargets every task at once, as
before.

**A destination is always a live agent of its name** (review rounds 3 and 4 on #55). When the
agent a token's alias names (`(project, macbook, harness)`) is a tombstone another machine's
rename left (folded into `desktop`), the merge neither follows it to that machine's survivor
nor revives it (which would hand that machine's history to another one). It frees the slot:
the tombstone keeps its id, history and fold but moves to a retired name,
`macbook~retired-<its full id>` (the full id, since a UUIDv7's leading digits are only the
time and repeat within about a minute: review round 5 on #55), so that machine's old id still resolves to
`desktop`; then a fresh live agent takes the name (`rename_agent` with `free_slot`). The
retired name never surfaces as a live choice: `~` is outside the host-name alphabet, so no
bridge can send it and no one can pick it; agent lists show only live agents; and the
Machines page skips folded names. `rename_host` keeps following such a fold, as before.

**Harness** (review round 4 on #55). Each move records the moved agent's harness, and a task
that asks for a harness (`eligible_harness`) only counts destinations of agents of that
harness; the live-agent guard counts only agents of that harness too. Two `mac` machines with
different harnesses, moved apart, leave a Codex-only task on the Codex machine's new name.

**Alias chains, from one map per token** (review round 5 on #55 and round 1 on #59,
follow-up `axl-0e99880d`). Each token's aliases (the target's and the source's together)
are read once, as one map, before anything is planned, and everything follows from that
map: an agent's destination is the end of its name's chain, and after every move each
alias is pointed straight at the end of its chain (an alias of a name to itself goes), in
the same transaction. With the target's `mac → macbook` and the source's `macbook →
desktop`, the machine ends on `desktop` and the alias `mac` leads there, so a bridge still
sending its oldest name resolves to the agent its session is on. Each rewrite is in the
report as a `host_aliases` note (`mac`: `now leads to desktop …`).

**Contradicting histories.** If a token's two histories contradict each other (the target
renamed it `A → B`, the source `B → A`), the map has a cycle. The merge does not guess: the
source's aliases on the cycle are removed again, the target's kept, and the report says
`contradiction for token …: the two servers' renames form the cycle B → A → B; the source's
alias is dropped and the target's kept`. Planning then runs on the target's aliases, so an
imported agent named `A` takes the target's name `B` and its bridge, still sending `A`,
resolves to it.

Every move is in the dry run, which is the same import rolled back. Row changes a move makes
(an agent created, cursors dropped, receipts materialised) are measured per table and
reported in `added` and `removed`.

Left out: a local project of a moved agent does not get the folder alias `rename_host`
records for it (`follow_local_project`), so a bridge in that folder under the old name opens
the project by key as before.

### Unique keys over remapped references (review round 2 on #53)

A remap can make two rows equal on a unique key that includes a remapped reference: two
source agents folded into one survivor (both names of a renamed machine) each hold a receipt
of one broadcast. Every such key is listed in `merge::COLLISIONS` with its rule, and
`every_unique_key_over_a_remapped_reference_has_a_rule` reads the unique keys (primary keys,
constraints, expression and partial indexes) from either schema and fails when one is
missing. The new rules:

- `message_recipients (message_id, recipient_agent_id, recipient_session_id)`: one receipt
  stays (the first in), with the earliest `delivered_at`, `read_at` and `acked_at` of the
  two, and the `acked_by_session_id` of the `acked_at` kept: read or acked under either name
  is read or acked.
- `task_projects (task_id, project_id)`: a duplicate, or one naming the task's own lead
  project, is dropped.

The others are the match rules above (host aliases, agents, cursors, settings, usage
allocations, per-project settings, delivery signals and versions).

**Cursors and unread mail** (review rounds 2 and 3 on #53). Several cursors can land on one
`agent_cursors` row: the target's and a source agent's that folds into its agent, two source
agents that fold into one survivor, or all of these. The row ends at the highest cutoff, and
no contributor's pending mail is lost: one helper (`deliver_pending`) sets the row to a
contributor's cutoff and materialises receipts with the store's own pending rule (the one a
project merge uses) before the row moves on. A cutoff applies to its own side's messages
only, so each is delivered while exactly those are in: the target's cutoff when its row is
first matched (no source message is in yet), every lower source cutoff after all messages are
in (`settle_cursors`; a source cutoff is past every target message, by the shift). Receipts
for mail that stays pending at the final cursor change nothing a reader sees. They count in
`added.message_recipients`.

### Sequence numbers

- `messages.seq` += the target's highest `messages.seq` (0 when it has none), and
  `setting_events.seq` += the target's highest `setting_events.seq`. Every source row lands
  after every target row, in its own order.
- `agent_cursors.acked_seq` += the messages offset. The source's cursor then means what it
  meant before: everything up to its last acked source message, and every target message
  before the merge, is seen. That matches what a brand-new agent gets (its cursor starts at
  the current maximum), so an agent that only existed on the source is not flooded with the
  target's old broadcasts. For a cursor on both sides the higher value wins.
- The identity counters (`messages.seq`, `setting_events.seq`, SQLite `sqlite_sequence`) and
  the outbox counter are moved past the new maximum, exactly as a fresh import does.

### Settings: newer wins, history kept

For a `(scope, key)` set on both sides, the newer `updated_at` wins (a tie keeps the
target's). The source's `setting_events` are imported either way (shifted), so both sides'
history survives. When the values differ the merge appends one `setting_events` row,
`actor = "axl move --merge"`, `at` = the merge time:

- source wins: `value` = the source's value, `previous` = the target's (overwritten) value;
- target wins: `value` = the target's value, `previous` = the source's (discarded) value.

Either way the last event for the key matches the value it now has.

## Server side

`POST /v1/admin/import?merge=true[&dry_run=true]`. `dry_run=true` without `merge=true` is a
400. The import runs exactly as before (same locks, same order checks, same count checks),
with three differences when merging:

1. the emptiness check is skipped;
2. each row goes through the merge step first (rewrite, shift, match): a matched row is not
   inserted;
3. the merge's own rows (the settings decisions) are inserted last, before the counters move.

The count check before COMMIT becomes: every exported table holds what it held before, plus
the archive rows inserted, plus the rows the merge added. Then a dry run rolls back and a
real merge commits.

The reply (200):

```json
{
  "mode": "merge",
  "dry_run": false,
  "imported": {"projects": 2, …},
  "matched": {"projects": 1, "usage_records": 97, …},
  "added": {"setting_events": 1},
  "manifest_counts": {…},
  "verified": "before_commit",
  "message_seq_offset": 12,
  "setting_seq_offset": 3,
  "notes": [{"table": "projects", "key": "github.com/acme/web", "action": "matched",
             "detail": "→ existing 0193…"}],
  "notes_truncated": 0
}
```

`imported[t] + matched[t]` equals the manifest's count for every table; the CLI checks that.
`notes` name every matched project, token, agent, host alias, setting, per-project setting,
PR link and release version (capped at 500; `notes_truncated` counts the rest). Matched
usage records, delivery signals and cursors are counted, not listed.

`GET /v1/admin/info` adds `"import_modes": ["fresh", "merge"]`.

## CLI

```text
axl move --from URL|local --to URL|local [--merge [--dry-run]] [--yes] …
```

- **Target empty**, no `--merge`: as before.
- **Target not empty**, no `--merge`:
  - interactive (and no `--yes`): it says what the target holds, runs the dry run, prints
    its summary and asks `Merge all of it into URL? [y/N]`;
  - otherwise it fails: `… pass --merge to merge into it (preview with --merge --dry-run)`.
- `--merge --dry-run`: runs the dry run, prints the summary, writes nothing anywhere, and
  stops (no repoint, no stop prompt). It needs no `--yes`.
- `--merge` interactive: the dry run first, then the confirmation.
- `--merge --yes`: merges without asking.
- `--dry-run` alone is a usage error (it previews a merge).
- A target whose `/v1/admin/info` does not list `merge` refuses `--merge` before anything is
  sent: `the target … cannot merge; upgrade it`.

The summary:

```text
Merge preview, nothing was written:
  project github.com/acme/web → existing 0193…
  agent mac/claude-code in github.com/acme/web → existing 0193…
  token "mac" → existing 0193…
  setting user done.auto_ack_days: the source's newer value 7 replaces the target's 3
  setting github.com/acme/web work.auto_start_peer_requests: the target's newer value true is kept over the source's false
  the source's messages are numbered after the target's (seq + 12), its setting history too (seq + 3)
  new: 2 projects, 4 agents, 30 tasks, …
  already on the target: 1 projects, 1 agents, 97 usage_records, …
  2 setting decisions are recorded in the settings history
```

## Rulings

1. **Query parameters, not a header,** carry `merge` and `dry_run`: they name what the
   request does where it is logged, and the body stays the plain archive. A flag is
   `true`/`1` or `false`/`0`; any other value or parameter is a 400. Compatibility is checked through
   `import_modes` in `/v1/admin/info`, never by hoping an old server rejects an unknown
   parameter (it would ignore it).
2. **The archive format does not change.** Merging is the importer's decision; any
   format-1 archive merges.
3. **An id already on the target that no natural key matches is a conflict**, as before:
   the merge aborts and names the table and key. That only happens when the target already
   holds a copy of some source rows (say, an earlier `axl move` of the same source); merging
   the same source twice is not supported.
4. **Folded rows are not updated.** A matched project, agent or token keeps the target's
   columns (display name, label, revocation). Only the settings-like tables (`settings`,
   `project_wake_settings`, `project_delivery`, `server_settings`) and cursors compare and
   update.
5. **A matched usage record drops its source allocations**, so its cost is never allocated
   twice.
6. **A PR link already on the target wins**; the source task is imported without its
   `task_prs` row (its review findings and stages, keyed by the task, still import).
7. **The dry run is the real import rolled back**: on SQLite it holds the write lock for its
   duration, on Postgres the import locks, as a real import does. It records nothing.
8. **The interactive offer runs two exports** (the dry run, then the real merge). The real
   merge reports its own numbers; if the source changed in between, those are the ones that
   count.

## Left out

- Merging the same source twice (re-running a merge), see ruling 3.
- Folding two different projects into one; a project matches only on its own key, alias or
  local folder.
- A UI for the merge.
