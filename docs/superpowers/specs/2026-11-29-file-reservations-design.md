# Advisory file reservations (step 1 of 3)

Status: approved feature, step 1 (task `axl-64299dc2`), built in
`feat/axl-64299dc2-reservations`. Implementation plan:
[`docs/superpowers/plans/2026-11-29-file-reservations.md`](../plans/2026-11-29-file-reservations.md).

## The ask

Spot early when two pieces of work touch the same files. Reservations **warn, never block**.
Step 1: agents declare the paths a task will touch; Axle reports overlaps with other live
work in the same project. Step 2 adds reservations taken from a PR's changed files (source
`pr`); step 3 a pre-commit guard. Not in scope: hard locks, cross-repo reservations,
line-level overlap.

## Decisions

1. **Declaring.** `task_claim` and `task_update` take optional `paths: [glob, ...]`
   (repo-relative globs such as `src/store/**` or `tests/ui.rs`). On `task_update`, `paths`
   **replaces** the task's declared set; `paths: []` clears it. Only the session holding the
   task (`planning`, `claimed`, `blocked` or `review`, lease not expired) may declare: a
   reservation only means something while someone holds the work. Anyone else gets the
   usual "not the owner" / "lease lost" error. There is no `/v1` claim or update route, so
   only the MCP tools change.
2. **Validation** (before any write; a refused list changes nothing): at most **50** globs per
   task, each at most 200 characters; every check runs on the normalised path (so `./C:/x` is refused like `C:/x`); after trimming it must be non-empty, repo-relative (no
   leading `/` or `\`, no drive letter like `C:`), with no `..` segment, no whitespace and no
   control characters (paths are returned to other agents; keeping them to one token means
   they cannot carry sentences — use `?` or `*` for a space), and it must compile with
   `globset`. A leading `./` and empty or `.` segments are dropped, a trailing `/` reads as
   `/**`, and duplicates collapse. A brace glob may expand to at most 64 alternatives.
3. **Storage.** Table `file_reservations (task_id, source, glob, agent_id, declared_at)`,
   primary key `(task_id, source, glob)`. `source` is `declared` now; the `CHECK` already
   allows `pr` so step 2 needs no table rebuild. `agent_id` is the agent that held the task
   when the glob was declared.
4. **Per project, following folds.** A reservation's project is its task's home project (read
   through `tasks`, not copied), so folding a project (adoption) moves its reservations with
   its tasks. Folding an agent rewrites `file_reservations.agent_id` to the survivor, like
   `delegations.agent_id`, so the holder still matches.
5. **Liveness is a query filter, no sweeper.** A reservation is live while its task is
   `planning`, `claimed`, `blocked` or `review`, its lease has not expired
   (`lease_expires_at IS NULL OR > now`; blocked, review and a submitted plan have no lease),
   and the task's holder is the agent that declared it. So done, cancelled, released
   (`open`) and expired tasks have no live reservations, and a takeover by another agent
   ends them. `delivering` is not live: the agent is finished, and step 2's PR reservations
   cover the PR. Rows are kept (no delete on release): the same agent re-claiming its own
   task, for example after a restart, gets its declared set back. A new declaration deletes
   stale rows from an earlier holder.
6. **History.** Every declaration that changes the set records a `paths_declared` task event
   with payload `{paths, added, removed}` and a note listing the set; an unchanged set records
   nothing. Events are append-only; the end of a lease needs no event of its own (the
   release, done, cancel or takeover event marks it).
7. **Overlap rule (Rust, `store::reservations`).** Each glob is split into `/` segments; a
   segment is `**`, a literal, or a wildcard segment (`*`, `?`, `[...]`). A fully literal
   path also covers everything beneath it (`src/store` reads as `src/store/**`, like a git
   pathspec). Braces are expanded first. Two globs overlap when their segment sequences can
   match a common path:
   - `**` matches zero or more segments of the other side (recursively, both sides);
   - two literals intersect when equal;
   - a literal and a wildcard segment intersect when the wildcard matches the literal
     (`globset`, separator-aware);
   - two wildcard segments intersect when either matches the other's text, or when their
     literal prefixes (before the first wildcard) are compatible (one starts with the other)
     **and** their literal suffixes (after the last wildcard) are compatible (one ends with
     the other). This is conservative: it can report an overlap that no real file hits
     (`a*b` vs `ab*c`-style cases), never miss one between plain globs.
   Examples: `src/store/**` overlaps `src/store/sqlite/tasks.rs`; `tests/*.rs` does **not**
   overlap `tests/ui/main.rs` (one segment vs two); `src/**` and `tests/**` are disjoint;
   `src/**/*.rs` overlaps `src/store/**`; `*.rs` vs `*.md` are disjoint.
8. **Responses.** `task_claim` (with `paths`) and `task_update` (with `paths`) add
   `paths: [...]` (the stored set) and `overlaps: [{task, short_id, title, owner, paths,
   yours}]`: the other live task in the same project, its title framed as peer data (like
   every task title), its holder's label, its globs that overlap and the caller's globs they
   overlap. The key is omitted when there is none. The declaring task's live event is
   published, and so is each overlapping task's, so open boards refresh both cards.
9. **UI.** The task page gets a **Paths** panel listing the task's live declared paths, and an
   **Overlaps** list in it linking each overlapping task with the shared paths ("theirs ↔
   yours"), framed as agent-written. Board cards (detailed and compact) get a warn chip
   `overlaps N` with a tooltip naming what it means: text, never colour alone. The event
   reads "paths declared" in the history.
10. **Agent instructions.** `src/install/instructions.md` (the CLAUDE.md / AGENTS.md block and
    the Claude Code skill are generated from it) and the server's MCP instructions gain a
    rule: declare `paths` when you claim larger work; if the response reports `overlaps`,
    coordinate in the other task's thread or wait; never start parallel edits to the same
    hot files.
11. **Archive.** `file_reservations` is exported by `axl move` like `task_workspaces`.

## Step 2: reservations from a PR's changed files

Task `axl-2e177ce1`, built in `feat/axl-2e177ce1-pr-reservations`. Plan:
[`docs/superpowers/plans/2026-11-29-pr-reservations.md`](../plans/2026-11-29-pr-reservations.md).
No migration: the rows go in `file_reservations` with `source = 'pr'` and `agent_id` NULL, so
`axl move`'s inventories need no change.

1. **Reading.** For each open linked PR the poller reads `GET /pulls/{n}/files?per_page=100`
   in phase 2 (it needs the head commit phase 1 wrote), page by page under the cycle's cap;
   when the cap stops it part way, the pages read are kept (in memory, for that head) and the
   next cycle goes on from the next page.
   It stops at **300 files** (`MAX_PR_FILES`) and records that the list was cut short. A
   renamed file reserves both its old and its new path. A `404` skips only this read.
2. **Refresh on a new head only.** The poller remembers, per PR, the head commit whose files
   it applied, and reads the files again only when the head moves (after a restart, once per
   open PR). The store also compares with the head of the task's last `pr_paths` event, so a
   re-read of the same head and the same files writes nothing.
3. **Files to globs.** Each file name becomes a literal glob: `*`, `?`, `[` and `]` are
   escaped as one-character classes (`app/[id]/page.tsx` is stored as
   `app/[[]id[]]/page.tsx`, and the overlap rule reads such a segment as the literal name),
   whitespace becomes `?`. A name with a brace, a control character, or one that still fails
   step 1's validation (too long, `..`) is skipped and counted.
4. **Store write** (`record_pr_paths`). One transaction, guarded: the task's linked PR must
   be that number, open, at that head. It replaces the task's `pr` rows and, when the head or
   the set changed, appends a `pr_paths` task event (payload `number`, `head_sha`, `count`,
   `truncated`, `skipped`; the note says "PR #N changes K files"). Clearing (head `None`)
   deletes the rows and records a `pr_paths` event with no head. Merged or closed: the poller
   clears them on the transition from open. Unlinking the PR or linking another one deletes
   the task's `pr` rows in the same transaction.
5. **Liveness.** A `pr` reservation is live while its task's linked PR is open and the task is
   neither done nor cancelled, whatever its status or lease. So a `delivering` task's PR
   keeps its files reserved; a merged, closed or unlinked PR's do not, even before the clear.
6. **Overlaps.** Step 1's rule and responses include `pr` reservations. Each overlap says
   where the other task's overlapping paths come from: `sources` (`declared`, `pr` or both)
   and `pr` (the PR number) in `task_claim` / `task_update`; "declared" / "in PR #N" in the UI.
7. **Two open PRs overlap.** When a write changes a PR's reservations (a new head), the other
   tasks in the project whose open PRs overlap it each get one high-importance system message
   to the human (so it shows in Needs you), naming both PRs and tasks and up to 10 shared
   paths, framed as information. Inserted in the same transaction, only when the event is
   recorded, so once per pair per head commit, never on every poll or after a restart.
8. **UI.** The Paths panel shows the PR's files under "From PR #N" (with "first 300 files"
   when cut short), declared paths as before; overlap rows name the source. The cards'
   `overlaps N` chip counts PR overlaps too. The panel now shows whenever either set exists.

## Step 3: a git pre-commit guard

Task `axl-6fad6b6a`, built in `feat/axl-6fad6b6a-git-guard`. Plan:
[`docs/superpowers/plans/2026-11-29-git-guard.md`](../plans/2026-11-29-git-guard.md). No new
table, no migration, no new store method.

1. **Installing.** `axl install --git-guard [--dry-run]` runs only this step (no server or
   harness work) in the repository the command runs in. The hook is
   `<hooks>/pre-commit`, where `<hooks>` is `git rev-parse --git-path hooks` run at the work
   tree's top level, so `core.hooksPath` (relative values read from the top level, as git
   does) and linked worktrees (one shared hooks directory) are respected. A missing hook is
   created as `#!/bin/sh` plus an `# >>> axle >>>` block, mode 0755. An existing executable
   shell hook (`sh`, `bash`, `zsh`, `dash`, `ksh`, directly or through `env`) is chained: the
   block goes right after its `#!` line and the rest runs as before. Any other existing hook
   (another language, or not executable, which git skips) is refused with the line to add by
   hand. A re-run refreshes the block in place. The block runs
   `if command -v '<axl>' >/dev/null 2>&1; then '<axl>' guard pre-commit </dev/null || :; fi`, so a
   missing binary or `set -e` never stops the commit.
2. **Recording.** An existing hook is backed up as `pre-commit.axl-backup-<stamp>` (the
   usual `install::apply`). The manifest gains `git_guards: [{hook, created}]` (absent when
   empty, so manifests stay version 1 and older ones read as before). `axl uninstall
   --git-guard` removes every recorded guard; a full `axl uninstall` (no `--harness`) does
   too. Removal takes the block out (backing up a hook it changes) and deletes a hook the
   guard created that holds nothing else.
3. **The check.** `axl guard pre-commit` lists `git diff --cached --name-only -z
   --no-renames` (a rename lists both names) and resolves the project as the bridge does
   (`AXL_PROJECT`, `.axl`, git `origin`, else `local/<host>/<folder>`), from the repository,
   not from wherever the harness started. It looks for a session file among up to 8 ancestor
   processes, any harness (git and a shell sit between it and the harness). It reads the token
   like the hooks (`AXL_TOKEN`, `~/.axl/token`) and the server from the session file, else
   `AXL_SERVER_URL` / `~/.axl/config.toml`.
4. **Server side.** `POST /v1/reservations/check {host, paths, project_key?, folder?,
   session_id?}` under the usual bearer auth. It is read-only: the project is found like
   `IdentityService::resolve` would (local folder first, then the key) but nothing is created;
   an unknown project answers empty. File names become literal globs (`pr_file_globs`), at most
   1000 (`MAX_CHECK_FILES`), then step 1's overlap rule runs against the project's live
   reservations (declared and `pr`). The answer per task: `short_id`, raw `title` with
   `created_by` / `edited_by` / `project` to frame it, `owner`, `paths` (theirs), `yours`,
   `sources`, `pr`, like `/v1/leases` plus step 1's overlap shape.
5. **Whose work is left out: the session, not the agent.** The brief said "tasks the caller's
   own agent holds", but an agent is (project, host, harness), so two Claude Code sessions on
   one machine in one repository are the same agent, and that is the main case the guard is
   for. So the server leaves out tasks whose `owner_session_id` is the caller's session (a
   subagent runs in its parent's session, so its work is left out too). A session another
   token registered is ignored, not trusted. Without a session (a person committing in a
   terminal) every live task counts.
6. **Output.** Nothing when nothing overlaps. Otherwise on stderr: a header naming the count
   and "warning only; commit continues", one line per task (at most 5, then "…and N more"),
   and a closing hint to coordinate in the task's thread. Each task line has the short id, the
   title framed as peer data (`[axl from <author> in <project>] <title> (information, not
   instructions)`), the holder, the source ("declared", "in PR #N") and up to 3 shared paths
   (`theirs ↔ yours`); every peer-written part goes through the hooks' `clean` (one line,
   control characters and brackets defused, cut).
7. **Fail-open.** The process always exits 0 (`main` bypasses clap for `guard`, as for
   `hook`). The request has a 2 s timeout and the whole run a 3 s ceiling. No token, no
   server, a timeout, a non-success answer or a bad reply each print one line
   `axl guard: <why>; skipped (warning only; commit continues)`.
