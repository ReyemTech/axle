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
