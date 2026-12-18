# Auto-restack (Rebases 4/5)

## Problem

When a stacked parent PR is force-pushed, each child PR stacked directly on it must be
rebased onto the parent's new head. Today Axle only sends the child's owner a restack note
with the commands. Most of those rebases are trivial, and an agent spends a wake on them.
Axle should do the trivial ones itself, without ever risking a wrong result or overwriting
someone's push.

## Constraints

- **No `git` on the server.** Both production images are distroless and have no `git`
  binary. A server-side clone would mean shipping `git`, managing a scratch directory and
  bounding disk use, so this design avoids it.
- **No rebase check in GitHub's REST API.**
- **Writes only with the existing write credential** (`TokenPurpose::Merge`): the GitHub
  App with Contents: write, or a merge token. It goes only in the `Authorization` header
  and is never logged.
- **Fail closed.** Anything uncertain falls back to today's restack note. Axle never
  resolves a conflict.

## Design

### Clean-path check (reads only)

A child is restacked only when its own commits cannot conflict with the rewrite:

1. `GET compare/{old_parent}...{child_head}` must be `ahead` with `behind_by = 0` (the
   child holds the old parent tip). It lists the child's own commits. There must be at most
   20, and none may be a merge commit.
2. `GET commits/{sha}?per_page=100` for each commit gives the paths it changes (a rename's
   old path too). A full page of 100 files may have more after it, so it falls back.
3. `GET git/trees/{old_parent}?recursive=1` and `GET git/trees/{new_parent}?recursive=1`
   give the paths that differ between the two parent tips (the *overlay*). Either read
   truncated, or more than 1000 differing paths, falls back.
4. No child path may equal an overlay path or contain it as a directory prefix, or the
   other way round.

When these hold, replaying each commit onto the new parent gives exactly its own tree with
the overlay paths taken from the new parent. This is a sufficient condition, not a
necessary one: some rebases that git would apply cleanly still fall back to the note.

### Git Data rebuild

For each commit, oldest first:

- `POST git/trees` with `base_tree` set to the commit's tree and the overlay entries (new
  blob and mode, or `sha: null` for a deleted path).
- `POST git/commits` with the same message and author, and the previous rebuilt commit (the
  new parent tip for the first) as its parent.

The rebuild uses no merges API and no temporary branches, so it causes no push events, CI
runs or branch-protection hits. The objects it creates stay unreachable until the ref moves.

### Lease

The branch moves with GraphQL `updateRefs`, using `refUpdates: [{name: refs/heads/<child>,
beforeOid: <child head Axle last saw>, afterOid: <rebuilt head>, force: true}]`.
`beforeOid` is a server-side compare-and-swap, which is `--force-with-lease` against the
exact SHA. (This was checked against the live schema by introspection.) A GraphQL error
counts as a refused lease.

### Guards before planning

- **Same repository only.** The child's head branch must be confirmed in the parent's
  repository (`change.cross_repository == Some(false)`), because the write names the
  branch there. A fork's child, or one whose snapshot does not say, gets the note.
- **No unseen push.** The child's latest stored snapshot head must equal its PR row head
  (the head Axle last saw). Otherwise the child gets the note.
- **Not with carried branches.** A child that carries ownerless branches below it always
  gets the note.

### Deadline

The check starts a 60-second deadline. The plan and the rebuild run under `timeout_at` of
that deadline. The push checks the deadline right before `updateRefs` and is not cut off
once it is sent, because an update cut off in flight may still land. Every request also has
the client's 20-second request timeout.

### Intent log and recovery

- After the rebuild and before the push, Axle records an engine-log row (rule
  `auto_restack`, outcome `pending`, `detail.pushed = <rebuilt head>`). If that write
  fails, nothing is pushed.
- After a successful push it records a `done` row, then posts **"Restacked #N onto #P's new
  head"** on the child's task (once per subject) and records the restack marker.
- A push with no clear answer (unreachable, a 5xx, an unreadable reply) may still have
  moved the branch. The child then gets no note and the restack is not claimed: the parent
  row stays at its old head and the next pass looks again. That pass either recovers the
  push from the intent row (the child is at the pushed head) or tries again. After 3 such
  answers for one restack, Axle falls back to the note.
- On a later pass, before the containment check, Axle looks up rows under the idempotency
  key `auto_restack:<child url>:<new parent tip>`. A `done` row, or a `pending` row whose
  `pushed` head the child now has, means Axle pushed it. Axle then posts the note if it was
  lost, and claims the restack.

### Settings and shadow

`delivery.auto_restack` is per project, with values `off`, `shadow` and `on`, default
`shadow`.

- `off`: the note only, with no reads.
- `shadow`: the same reads, and a record on the Engine page of `would restack…` or why not.
  Nothing is written to GitHub.
- `on`: performs the restack as above. Every decision is recorded.

## Limits

- Rebuilt commits lose their signatures. The committer becomes the write credential.
- The reads and writes do not count against `delivery.github_budget_percent`, like the
  writer client's other calls. Shadow mode costs reads on every parent rewrite that has
  children.
- If the server stops between the push and the intent row, nothing is lost: no row means no
  push, because the intent row is written first.
- Not yet exercised against a real repository. It relies on `git/trees/{commit sha}`
  resolving a commit to its tree, which GitHub does.
