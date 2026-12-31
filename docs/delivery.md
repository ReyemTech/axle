# Delivery stages

A task is not finished when its agent says so. The pull request still has to merge, and
perhaps ship. Delivery stages let Axle keep such a task visible on the board (in the
**Shipping** column, tagged with what it waits on, or in one column per stage; see
[the board](web-ui.md#board)) until the work lands where you care about. Stages are off by default; a project without them
behaves exactly as before.

- [Stages](#stages)
- [Turn stages on](#turn-stages-on)
- [Link a task to its pull request](#link-a-task-to-its-pull-request)
- [What happens at `task_complete`](#what-happens-at-task_complete)
- [Moving a task along](#moving-a-task-along)
- [Which stage unblocks what](#which-stage-unblocks-what)
- [Parents](#parents)
- [Turning stages off](#turning-stages-off)
- [Released and Deployed: generic signals](#released-and-deployed-generic-signals)
- [GitHub](#github)
- [Stacked pull requests](#stacked-pull-requests)
- [Released and Deployed from GitHub](#released-and-deployed-from-github)
- [History](#history)

## Stages

There are four, in order: **In PR**, **Merged**, **Released**, **Deployed** (`in_pr`,
`merged`, `released`, `deployed`). A project enables any subset. The last enabled stage is
where a task becomes `done`.

A task waiting on a stage has the status `delivering`. It keeps its owner as the record of
who did the work, holds no lease, and cannot be claimed. Agents cannot move it through MCP;
only you can, from the web UI.

## Turn stages on

On the [Projects page](web-ui.md#projects), open **Delivery** on the project's row,
tick the stages you want and press **Save stages**. Turning a stage on applies to tasks
completed from then on; done tasks are not reopened, with one exception: a task an agent
completed while the project had no stages, whose linked PR is still open, is picked up. On
its next tick, once a GitHub read shows the PR open, the delivery engine moves it to
`delivering` at In PR, once, with a `pr_linked` event marked `resumed`. A task you marked
done, one whose PR already merged, and one completed while In PR was already on (it reached
its last stage then) stay done. A completion with stages on now records `delivery_on` on its `done`
event; one recorded before that cannot tell an In PR-only project from one without stages,
so it is treated as done while delivery was off.

## Link a task to its pull request

There are three ways, plus a [fallback match](#fallback-match-by-short-id) when the GitHub
source is on. Axle does not call GitHub for any of the three.

| Way | Who | How |
|---|---|---|
| Report | The agent | `task_update { id, pr: "<url>" }`, as soon as the PR exists. |
| At completion | The agent | A pull request URL of the project's repository in `task_complete`'s `links`, if none is linked yet. The first such URL is linked. Only in a project with stages enabled; without stages, `links` are recorded but nothing is linked. |
| Link PR | You | The **Link PR** form in the task page's Delivery panel. |

The URL must be a pull request in the project's repository, for example
`https://github.com/acme/web-app/pull/42` for the project `github.com/acme/web-app`, or in
the repository of a project taking part in the task (its `add_projects`; a subtask uses its
top-level task's). A project key with more path (`github.com/acme/mono/web`) maps to its
repository `acme/mono`; several projects may share one. A PR in the repository of another
registered Axle project is linked too, and that project is added to the task (to the
top-level task, for a subtask) as taking part, with a `projects_added` event and a note in
the thread; the PR is listed under that project, while the task's own project keeps
deciding its delivery settings. The delivery engine also reads the repository of every
linked PR it follows (in flight, including a done task's late link, or settled in the
last 30 minutes), so such a PR is followed even when its project has no stages of its own. A repository no project has is refused: register it first (Projects in the UI,
or the GitHub App sync).

The owner or creator may report a PR in any status except `cancelled`. A `done` task takes a
late link while its own PR has not merged. When the PR is numbered and the task's project has
delivery stages, linking starts delivery at In PR: the task returns to `delivering`, and its
previous completion time and acknowledgment are cleared. Merge, release and deploy advance
the task through the enabled stages; reaching the last enabled stage completes it again and
records a new `delivered` event. New unresolved review findings before delivery completes
send the task back to `claimed` and wake its owner. Without delivery stages (or for an
unnumbered link), the task stays `done`. A done task linked late before links did this, or
before its project had stages, is recovered by the delivery engine: when a GitHub read in the
same engine tick shows its late-linked PR still open, the task moves to `delivering` the same
way, once, with a `pr_linked` event marked `resumed`. A late-linked PR closed without merging is no longer
followed. The late links alone decide: a PR linked before the task was done (still open when
it was marked done, say) is not followed and does not hold them back, unless the task was
completed while its project had no stages ([Turn stages on](#turn-stages-on)). A task holds a stack of
PRs: each PR reported is added to it, never replacing
the others, until the task is merged. The stack is ordered by base branches (a PR whose base
is another PR's head branch follows it), then by when each PR was linked; a closed, unmerged
PR sits last. The delivery engine follows every PR of the stack
([PR stacks](#pr-stacks)). Where one PR stands for the task (the card's chip, the stall
rules), it is the last open PR of the stack, else the last merged one; **Merge PR** merges
the first open one. `task_update`'s response says where a reported PR landed
(`pr_stack`: `PR #13 is 2 of 2 of this task`). The owner or creator removes one PR with
`task_update { unlink_pr: "<url>" }`; you remove the task's current PR with **Unlink PR**.
Neither works once the task has merged, nor on a cancelled task.

Errors an agent can see:

- `pr must be a pull request in github.com/acme/web-app` (not a pull request URL)
- `github.com/hivepipe/saas isn't an Axle project yet: register it (Projects in the UI, or the GitHub App sync), then link again`
- `PR #42 is already linked to task <id>`
- `this task was already merged via #42; open a new task for follow-up work`
- `https://github.com/acme/web-app/pull/42 is not linked to this task` (`unlink_pr`)

**Short id.** Every task has a short id, `axl-` plus the last 8 hex digits of its id, for
example `axl-4deae8e3`. `task_claim` returns it as `branch_hint` and `task_get` as `short_id`;
the board card and task page show it. Agents are told to put it in the branch name; with the
GitHub source on, a PR whose branch or title holds it is linked on its own, and a PR whose
branch holds it is added to the stack of a task that already has PRs (see
[below](#fallback-match-by-short-id)).

The rules agents get at session start say the same: report the PR at once with
`task_update`, put the short id in the branch name, and after `task_complete` consider the
task handed over.

### The last push

After a shell call that runs `git push` (also `cd <dir> && git push` and `git -C <dir>
push`; only a push of the checked-out branch to `origin`, not a dry run), the
`post-tool-use` hook reads the pushed folder and reports, with
[`POST /v1/push`](http-api.md#post-v1push):

- the worktree root and the checked-out branch;
- the head `origin/<branch>` holds after the push (always origin's, where the PR lives);
- whether anything was left unpushed: the checked-out commit is not that head (commits
  ahead, a reset, a rebase), or the tree is dirty (untracked files included).

Axle records it on each task the session holds (planning, claimed, blocked, review or
delivering) whose workspace is that worktree on that branch, or that has a linked PR with
that head branch and no workspace on the same branch in another worktree; the push replaces
the task's previous one. After a push that left nothing unpushed, the hook re-reads that
worktree on each later edit or shell call. Once it finds anything else (an edit, a commit,
another branch or head, a push of another branch from that worktree, a worktree git cannot
read) it reports that push as unpushed, so a clean push never outlives the work that
follows it. A report that does not reach the server is sent again on a later call. A
watch's report never replaces a newer push recorded for another branch of the task, and
every report carries the time the hook read the worktree: one observed before the push the
same session last recorded is refused, so a retried or late report never moves the record
backwards. Reports also carry the hook's clock at sending, so the server can tell whether a
report was observed before the task's workspace last moved, even when the agent's clock
runs behind or ahead; such a report is refused too. When a
task's workspace moves to another worktree or branch, its recorded push counts as unpushed
until the next push.

A PR is **handoff-ready** when its task is claimed or delivering, the PR is open, and the
task's current owner session last pushed the PR's head branch at the PR's head with nothing
left unpushed: everything needed to fix the PR is on the branch. Anything unknown counts as
not ready. The hook is fail-open: outside git, on a detached head, or with no
remote-tracking ref it sends nothing.

### Changed hunks

To tell branches that touch the same lines from branches that only touch the same files,
Axle keeps each task branch's changed hunks at its latest head (one set per task and
branch, in `task_branch_hunks`; [region overlap](#region-overlap) reads them). Two sources
feed it:

- **The push report.** On a fresh push the hook runs `git diff --unified=0` from the merge
  base of the pushed head and origin's default branch (`origin/HEAD`, else `origin/main` or
  `origin/master`) and sends the result with the report (`hunks`). Each range is in lines of
  the file at the merge base. A Rust file's range widens to the innermost enclosing `fn` or
  `impl` block (doc comments and attributes included), found with a brace scan of the file
  at the merge base that skips strings, chars and comments; any other file's range, and a
  Rust range no block encloses, widens by 5 lines. Binary files are left out, an added
  file has no base lines. The read is capped (one second, and only the hook's network
  budget left past 1.2 s kept for sending the report, skipped under 300 ms; 64 Rust files
  read, 8 MiB of diff, 300 files and 64 KiB sent) and fail-open: any failure, even a crash
  of the read, sends the report without it.
- **A linked PR's patches** are read to refresh its changed-file list and migrate older
  snapshots that have no patch data. GitHub does not expose the patch's merge-base SHA, so
  these ranges are not used for region comparisons. When a PR advances to a new head,
  storing its unknown-base patch set replaces any hook ranges recorded for the previous
  head; that prevents stale ranges from continuing to trigger overlap warnings. If the hook
  reports ranges for that same head, the known-base hook set remains preferred.

A newer set (a later read time) replaces the stored one for another head, or for the same
head from the same source (a retargeted PR's patches change without a new head); at the
same head the hook's set replaces a PR's whichever was read first, never the reverse.

### Region overlap

Each time a task's comparable hunks change (a fresh push report), Axle compares them with the
hunks of every other live task in the project: tasks not `done` or
`cancelled`, leaving out a branch whose PR merged or closed, or is stacked on another task's open
PR (already ordered; its lines are not against the default branch). It compares on read,
nothing extra is stored. A comparison is made only when both sets have the same known merge-base
commit; sets with an unknown or different base are skipped because their line numbers may not
refer to the same file contents. This means branch overlap warnings need a hook push report
for each branch whose ranges share a known base. Files are matched by their path at the merge
base (a rename's old path), and for each pair of tasks the worst kind over all their branches
counts:

- **Same region:** a range of one branch meets a range of the other (the same `fn` or
  `impl`, or lines within the 5-line widening of each other), or both add the same new file.
  Each task's thread gets one system note, "Same code as task axl-…", naming up to three
  places and the recommended order for the two branches that meet: the older open PR first, a task with an open PR before
  one without (it is closer to merge), else the task created first. The first task is told
  to carry on. The second gets the command to stack on the first:
  `git fetch origin && git checkout <yours> && git rebase origin/<first> && git push --force-with-lease origin <yours>
  && gh pr edit <n> --base <first>`, or, with no PR yet, to start its branch from the first's
  and open its PR with that base. Either may disagree in the other's thread (`task_post`).
  The note is posted once per pair and thread (by its subject, checked and inserted under
  the task's lock, so concurrent pushes on any replica post it once), without a wake; a later push
  of the same pair posts nothing new. The board card shows **overlaps #390 (same code)** (the
  other task's oldest open PR, else its short id).
- **Same file, different code:** both change the file, in ranges that never meet. No note;
  the task page's **Same code** list shows it as "touches the same file, different code: no
  action".

A set cut short (more than 300 files or 64 KiB) compares only the files it kept.

### Follow-ups any agent can claim

Review feedback, failing CI, failed merge-queue checks, a conflict and a restack on a PR are noted in its task's thread
and wake the owner, as before. When the owner is not there to act, the fix can go to another
agent: on each observation of a **handoff-ready** PR whose owner session has been busy (since
its turn started), quiet (no turn reports and no tool call) or offline (no heartbeat) for
[`work.followup_owner_grace`](configuration.md#pr-follow-ups) (5 minutes by default), Axle
opens a subtask of the task for each fix it needs. A live owner that is not idle also counts
as away once the fix's note (the review or CI note) is that old, however many new turns it
started since, unless it pushed to the PR after the note. A fix held only by the grace is read
again when the grace ends, so its subtask opens then even if nothing else happens on the PR:

| The PR | Subtask |
|---|---|
| has open review feedback (as the review note counts it; a re-raised thread does not count) | **Fix review on PR #N** |
| fails CI (not while the failure is held as "main is red") | **Fix CI on PR #N** |
| was removed from the merge queue because its merge-group checks failed (`failed_checks`), once its dequeue note went out; the body names the failing jobs and the merge-group run. A `merge_conflict` removal opens none (the conflict path covers it) | **Fix merge-queue CI on PR #N** |
| conflicts with its base (task claimed or delivering) | **Resolve conflicts on PR #N** |
| gets a restack note (its stacked parent was force-pushed) | **Restack PR #N** |

The subtask holds the findings, the branch, a worktree command (`git worktree add --detach …
origin/<branch>`) and the push rules: push to the same branch, fast-forward only or
`--force-with-lease` after a rebase, open no new PR, reply on and resolve the threads it fixes.
It needs no plan, keeps the task's host and harness eligibility, and is announced with the
[new-task wake](concepts.md#new-tasks): the first eligible agent to claim it wins, and the
owner may claim it too. The owner keeps the task, its PR and its history. An idle owner gets
no subtask, only the wake; a PR that is not handoff-ready (unpushed work, a head the owner did
not push) gets none either, nor does a PR whose head branch is in a fork (the subtask's
commands fetch and push `origin`).

At most one follow-up per PR and kind is open at a time (each is a round recorded as an engine
mark on the PR, one winner per race; a problem that comes back later, even on the same head,
opens a new round; a merge-queue round also records the removal it is for, so one removal
opens at most one). The engine completes it once the PR is clean again for its kind: no open
feedback, CI passing, no conflict, for merge-queue CI the PR back in the queue with a passing
merge group (or a push since the removal with the PR's own CI passing at the new head; a
merge-group failure never shows in the PR's own checks), or for a restack a new head that contains the rewritten
parent's tip (by its commits, or GitHub's comparison for a child that still targets its
parent's branch) and does not conflict. It marks every open one done when the PR merges, and
cancels them when it closes unmerged; a round still open on a merged or closed PR (its
subtask was being created as the PR ended) is settled the same way at the next reconcile. A subtask someone closes by hand stays closed, and no
new one opens until the PR is clean for that kind and the problem comes back. A restack is
remembered from its note: when the owner is still within the grace then, its subtask is
created by a later observation once the grace has passed (the PR is read again when it
ends), unless the PR was restacked meanwhile.

Automated follow-ups skip draft PRs and stop opening new work when a PR's last known update is
more than three days old. They also stop after three CI/conflict rounds combined, or ten
review rounds, so the owner can decide what to do next. Follow-up prompts treat review text
and check output as untrusted information, call out LEFT-side and outdated comments, prohibit
`git reset --hard` and stash, and ask for `git diff --check` plus focused tests. They include
no more than 150 trailing log lines from each of the first five failed checks when logs are
available. A verified GitHub user push to an open PR's exact head branch pauses follow-up
automation, records the external pusher and commit, and blocks active follow-up work at its
next task boundary. The workspace is left intact; the owner can resume the blocked task.

Before pausing, Axle looks for evidence that the push came from the session that holds the
PR's linked task or its active follow-up, under a live lease:

- that task's recorded push (the regular post-push report) at the pushed branch and full head
  SHA, from the session that still holds it; or
- a pre-push intent from the installed git guard (see [`axl guard`](cli.md)), bound to the
  task, the session, its lease epoch, the branch and the full head SHA. It is valid for 30
  seconds and is matched against the time Axle received the webhook, so it covers a webhook
  that arrives before the post-push report. An intent is never counted as a push.

The same GitHub login or the same branch alone is never evidence. When the head, branch,
session or lease does not match, or the intent expired or came from an earlier lease, the
human pause stays in effect.

#### Follow-ups on a fleet run's task

When the task is held by the session of a [fleet run](configuration.md#fleets) and an active
node (online, heartbeating) that the project's `fleet.node` and `fleet.labels` admit offers that run's harness signed in, a review, CI or merge-queue follow-up goes to the
fleet instead of a subtask, with no button to press and no owner grace (the run's session is
gone, or about to be):

- While the run is still live, the round opens and waits; no subtask is created for it.
- Once the run has ended, the next observation of the PR queues one `followup` run for the
  task (reason `followup`, the ended run's harness). It claims the task and takes it over
  where it stands. A run that has not started yet serves every round open on the task (a
  round that opens while one is already running waits for it to end), and each round is
  handed out once: later observations queue no more for it. The node's capacity still
  applies, so a full node leaves the run queued.
- If that run ends (done, cancelled, lost without a retry, or failed) with the PR still
  unclean for the round and no run of the task live, the round goes the subtask path above,
  never to the fleet again.
- The round closes as any other once the PR is clean for its kind.

Conflicts and restacks keep the subtask path. With no such node (none enrolled, offline, removed,
draining or signed out of the harness), a PR from a fork, or a task an agent holds, follow-ups
work as described above.

#### One pusher at a time

While another session holds a follow-up (claimed, lease live), its PR's branch is that
session's to push. The task's thread gets one note when the follow-up is claimed:

```text
PR #41's branch `feat/axl-8a045c4c-store` is being fixed by github.com/acme/infra/build-02/codex (follow-up axl-0c9f2b11). Don't push to it until that's done.
```

The same line ends every wake and engine note about the task while the follow-up is held. When
the follow-up is done, cancelled or released, its holder's lease runs out (noticed at the PR's
next observation), or the owner's own session takes it, a second note says the owner can push
again (fetch and continue from origin, since the helper may have rebased), or names who still
holds the branch when another follow-up of the PR does. The
[git guard](cli.md#git-pre-commit-guard) warns any other session that commits (an empty commit too)
or pushes on that branch, also when the owner's own session holds the follow-up; the holder
gets no warning, and an owner holding its own follow-up gets no notes about it.

#### Claiming a follow-up

The installed [agent instructions](harnesses/claude-code.md#instructions) tell an agent that
claims a follow-up on another agent's PR to follow the subtask's body and never take over the
parent task. The body carries the rest:

- work in a worktree of the PR's branch (`git worktree add --detach … origin/<branch>`);
- push to that same branch (`git push origin HEAD:<branch>`), fast-forward, or
  `--force-with-lease` only after a rebase; open no new PR;
- reply on and resolve each review thread it fixes, then `task_complete` the follow-up with
  evidence.

The owner learns the rest from the notes above: don't push while the branch is held, and once
the branch is free again, fetch and continue from the branch on origin (the helper may have
rebased it), moving any commits made meanwhile with
`git rebase --onto origin/<branch> <old head>`. A follow-up that rewrites a PR's branch leaves
its stacked children alone: their restack notes still go to each child's own task.

## What happens at `task_complete`

| Project stages | Task has a linked PR | Result |
|---|---|---|
| none enabled | any | `done`, as always; turning stages on later picks up its open PR ([Turn stages on](#turn-stages-on)) |
| some enabled | no | `done` (the task skips the stages) |
| some enabled | yes | `delivering`, at the furthest stage already reached, at least In PR |

If the PR has already reached the last enabled stage, the task goes straight to `done`. The
result carries a `next_step`: "Delivery is tracked by Axle; this task moves to done when it
reaches <Last stage label>. Nothing more to do." so the agent does not poll.

`done_at`, and with it the board's unseen window and auto-ack, starts when the task reaches
`done`, not when the agent completes it. A `delivering` task is never hidden from
`task_list`.

The task object's `delivery` field ([MCP tools](mcp-tools.md)) is `null` in a project with
no stages enabled, even when a PR is linked by hand. Linking with `task_update { pr }` or
**Link PR** still works there; the task page shows the PR.

## Moving a task along

On the task page, the Delivery panel lists the stages and where the task is. Two buttons
move it, both human only:

- **Advance stage** moves it one stage forward.
- **Mark done** finishes it and skips the remaining stages, after a confirmation.

Moves are forward only. A task whose furthest stage precedes the first enabled stage (the
project starts at Released and the PR is only open) sits in the first enabled column, reading
"waiting for Released". You can also force release a delivering task (back to `open`, the PR
link kept) or cancel it.

## Which stage unblocks what

Every stage move (Advance stage, a merged PR, a release or deploy signal) and every finish
checks the tasks that depend on the task that moved. A
[blocked-by link](concepts.md#blocked-by-dependencies) or a block waiting on a task
(`waiting_on.task`) names the stage it waits for, its `until`:

| `until` | Freed when the blocker… |
| --- | --- |
| `merged` | reaches Merged, Released or Deployed, or is done |
| `released` | reaches Released or Deployed, or is done |
| `deployed` | reaches Deployed, or is done |
| `done` | is done |

A cancelled blocker frees every blocked-by link and every wait on it. Left out, `until` is
`released` for a dependency on a task in another project whose Released stage is on and whose
release source is not `none`, else `merged`. A project without a Released stage never
releases, so a link waiting for `released` on one of its tasks is freed when that task is
done. Each dependency is freed once: the stage after the one that freed it moves nothing.
The unblock note and event carry the stage reached and, for a release, its version and URL
from the signal (cut to 64 and 300 characters).

### Exactly-once notices

Every notice a stage issues is recorded in a ledger, `dependency_notices`, in the same
transaction as the stage move: one row per task told, task that moved, stage and kind
(`unblock` for a dependent it freed, `fyi` for a task linked by `relates` or `follow-up`; see
[Related tasks](concepts.md#related-tasks)). The note is written only when its row is new, so
a replayed signal, a repeated Advance stage or two moves racing each other never send a
second note. After the move commits, the wake of each `unblock` notice is recorded on its row:
`sent` (the owner woken, or the task announced or routed to a session), `deferred` (it waits
for a turn to end, or in the queue: nobody free, wake-ups paused, quiet hours) or `none`,
with a short reason. FYI notes never wake anyone. The ledger is not exported by
`axl archive`; the notes themselves are in the exported threads.

## Parents

A parent follows its children. A child counts as closed when it is `done` or `cancelled`;
`delivering` is not closed. When every child is `done`, `delivering` or `cancelled` and at
least one is `delivering`, the parent becomes `delivering` at the **minimum** stage of its
delivering children, and follows them forward. It becomes `done` only when all its
non-cancelled children are `done`. This holds whatever the parent's own project's stages: a
child in another project that runs past them, or a parent in a project with no stages,
keeps the parent `delivering` until the child is `done`.

A parent still `claimed`, `blocked`, `open` or `review` once its subtasks close finishes on
the [released sweep](#auto-complete) when its own PR reached the last stage, or it has none
and a subtask delivered.

The parent's thread gets one `child_done` per child, when that child reaches `done` through
delivery, not when its agent completes it into `delivering`. **Mark done** on a parent
finishes only the parent; its delivering children stay `delivering`.

A parent with its own PR shows the minimum stage of that PR and its children, but its own
actions follow its PR alone: **Advance stage** moves the PR one stage on from where the PR
is, **Unlink PR** is refused only once the PR merged, and the task page offers **Advance
stage** only while the PR has an enabled stage left. A parent without a PR acts from the
stage it shows.

When the parent rule finishes a parent, the parent keeps the furthest stage it reached: the
minimum it showed, or its own PR's stage if that went further. So a release of the parent's
own PR that closes it (its subtasks already done) leaves it `done` at **Released**, with its
version chip, not at the derived **Merged**. Upgrading runs a one-time fix for parents that
closed this way before: each `done` task is raised to the furthest stage its own PR
recorded.

This carries up the tree. When a child's delivery finishes its parent, the grandparent's
thread hears that the parent is done, and if that closed the grandparent's last open child,
its coordinator gets the high-importance "child tasks complete" note and a `claimed`
grandparent moves to `review`.

## Turning stages off

Unticking stages recomputes every delivering task. One at or past the new last stage goes to
`done`; the others stay at their furthest enabled stage. Unticking all of them moves every
delivering task in the project to `done`, with the history note "delivery stages turned off",
except a parent that still has a delivering child (see [Parents](#parents)) or a child that is
open again (a force-released child, say). A task the stage change finishes is announced like
one finished by **Advance stage** or **Mark done**: its parent's thread gets `child_done`, and
so on up the tree.

## Merging a local project

When a local project is merged into an existing git project
([adopting a git remote](concepts.md#adopting-a-git-remote)), the git project keeps its own
stages. If it has none, it takes the local project's ticked stages, with its own repository.
PR links and the delivery log move with the tasks. The local project's delivering tasks are
then recomputed against the git project's stages, exactly as when you change them: a task at
or past its last stage goes to `done`.

## Released and Deployed: generic signals

Anything that knows a version was released or deployed can say so: a CI job, a Pulumi run, an
ArgoCD hook, or you at a terminal. It works for every project key, on GitHub or not.

### Sources

In the project's **Delivery** panel on the Projects page:

- **Release source**: **GitHub releases** or **GitHub tags** (`github.com` projects only;
  see [Released and Deployed from GitHub](#released-and-deployed-from-github)), **Generic
  only** (signals from `axl report` and the webhook) or **None** (released signals are
  refused and logged as `refused`).
- **Tag prefix** (`github.com` projects only): scopes GitHub releases and tags, for example
  `v*` or `web-v*`.
- **Deploy source**: **GitHub deployments** (`github.com` projects only), **Generic only**
  or **None**, for deployed signals.
- **Required environment** (default `production`): only a deploy to this environment moves a
  task to **Deployed**. The match ignores letter case and is exact otherwise, so `prod` is not
  `production`: such a deploy is noted on the task (`deployed staging` on its card,
  `environment_deployed` in its history) and moves nothing.

A `github.com` project starts with GitHub releases and GitHub deployments; other keys never
see the GitHub options (a form that sends one anyway is refused). Generic signals are accepted
alongside a GitHub source too, and the first signal wins. A signal is refused while the
project has no stages turned on.

### How a signal finds its tasks

Without GitHub, Axle computes no containment: a signal names what it ships exactly.

| Signal | Matches |
|---|---|
| `released <version>` | each `--task` (a task id or `axl-` short id of the project), and with `--sha` every in-flight task whose PR's merge commit starts with that SHA |
| `deployed <env> <version>` | the tasks a release of that version recorded; else, when the version is 7 to 40 hex digits, every in-flight task whose merge commit starts with it |

A short SHA that prefixes several merge commits moves all of their tasks (you named it). A
version never released, or a SHA no task merged as, is logged as `unmatched` and moves
nothing. A task with open or merged PRs in more than one repository is left out of every
generic signal, even one naming it with `--task`: it is not recorded with the version and
does not move, and the result line says so ("1 task with PRs in several repositories left to
the delivery engine"). The [GitHub source](#released-and-deployed-from-github) moves it once
each repository shipped; **Advance stage** on the task page still moves it by hand. Moving to Released marks Merged as implied when the task had not reached it; a
deploy marks Released implied likewise. A task at the project's last enabled stage becomes
`done`.

Field rules: version at most 128 characters of `A-Z a-z 0-9 . _ + / -`; environment at most
64 of `A-Z a-z 0-9 . _ -`; SHA 7 to 40 hex digits; URLs `https` only, at most 2 KB. A field
that breaks its rule refuses the whole signal with a message naming the field.

### `axl report`

```sh
axl report released v1.4.2 --task axl-4deae8e3 --url https://ci.example.com/runs/812
axl report released v1.4.3 --sha 3f2a9c1
axl report deployed production v1.4.2 --url https://ci.example.com/deploys/77
axl report deployed staging 3f2a9c1 --soft
```

It prints what happened, for example `released v1.4.2: 3 tasks moved to Released`,
`deployed production v1.4.2: 2 tasks moved to Deployed` or
`released v1.4.2: 0 tasks moved (unmatched)`. With `AXL_DELIVERY_URL` and
`AXL_DELIVERY_SECRET` set it sends the project's [signed webhook](#signed-webhook) (each
report its own `X-Axl-Delivery` id); otherwise it uses the machine's agent token and the
project from `--project`, `AXL_PROJECT`, `.axl` or the git `origin`. `--soft` makes it
fail-open for scripts: any error is one stderr line and exit 0. See [the CLI](cli.md#axl-report).

### Signed webhook

The webhook needs `AXL_SECRET_KEY` on the server ([configuration](configuration.md)). In the
project's **Delivery** panel press **Create signing secret**: the URL and the secret
(`axd_…`) are shown once; afterwards only the secret's fingerprint, with **Rotate** (new
secret, same URL) and **Delete**. Store them as `AXL_DELIVERY_URL` and `AXL_DELIVERY_SECRET`
in your CI's secrets.

`POST <url>` with a JSON body
`{ "kind": "released" | "deployed", "version", "sha"?, "environment"?, "url"?, "tasks"? }`,
`X-Axl-Timestamp` (Unix seconds), `X-Axl-Signature: sha256=<hex HMAC-SHA256 of
"<timestamp>.<body>">` and optionally `X-Axl-Delivery` (an id: the same id twice is a replay,
answered `409`). Status codes are in the [HTTP API](http-api.md#post-hooksdeliveryhook_id).

Signing in shell, when `axl` is not installed:

```sh
ts=$(date +%s)
body='{"kind":"released","version":"v1.4.2","tasks":["axl-4deae8e3"]}'
sig=$(printf '%s.%s' "$ts" "$body" | openssl dgst -sha256 -hmac "$AXL_DELIVERY_SECRET" -r | cut -d' ' -f1)
curl -fsS -X POST "$AXL_DELIVERY_URL" \
  -H 'Content-Type: application/json' \
  -H "X-Axl-Timestamp: $ts" \
  -H "X-Axl-Signature: sha256=$sig" \
  -H "X-Axl-Delivery: ${CI_JOB_ID:-$ts}" \
  --data-binary "$body"
```

The signature covers the exact bytes sent; send the body with `--data-binary` so nothing
rewrites it.

### Task hook

`POST /hooks/task/<hook id>`, the same hook id and secret as the delivery webhook, turns an
event into a task through the project's [`work.triggers`](configuration.md#event-triggers).
The Delivery panel shows its URL as **Task hook URL** under the webhook URL. The body is any
JSON object up to 64 KB, signed the same way; `X-Axl-Delivery` is required here (it is the
replay guard, and the key of a rule without one). Each hook takes 60 requests a minute, on
a bucket of its own.

| Status | When |
|---|---|
| `202` `{"outcome":"created","task":"axl-…"}` | A rule matched and opened a plan-first task |
| `200` `{"outcome":"folded","task":"axl-…"}` | The key's task is still open: the event is a post on it |
| `202` `{"outcome":"ignored"}` | No `on: webhook` rule matched |
| `429` | Over 60 a minute, or the project's triggers already created 10 tasks this hour (nothing is created; the same delivery id can be retried after 2 minutes) |
| `409` | The `X-Axl-Delivery` id was seen before, or is being applied (a failed one can be retried after 2 minutes) |
| `401`, empty | A missing header (`X-Axl-Delivery` included), a timestamp more than 300 s off, or a wrong signature |
| `400` | A body that is not JSON |
| `413` / `404` | A body over 64 KB / an unknown hook or no `AXL_SECRET_KEY` |

```sh
ts=$(date +%s)
body='{"action":"opened","issue":{"id":42,"title":"Login is broken"}}'
url=${AXL_DELIVERY_URL/\/hooks\/delivery\//\/hooks\/task\/}
sig=$(printf '%s.%s' "$ts" "$body" | openssl dgst -sha256 -hmac "$AXL_DELIVERY_SECRET" -r | cut -d' ' -f1)
curl -fsS -X POST "$url" \
  -H 'Content-Type: application/json' \
  -H "X-Axl-Timestamp: $ts" \
  -H "X-Axl-Signature: sha256=$sig" \
  -H "X-Axl-Delivery: issue-42-opened-$ts" \
  --data-binary "$body"
```

The task is created in the hook's project and reads `[axl from trigger in <project>]` to
agents: its picked text is data from outside, not the owner's words.

### Examples

**Pulumi.** After `pulumi up` succeeds in CI:

```sh
pulumi up --yes --stack production
axl report deployed production "$(git rev-parse HEAD)" --url "$CI_JOB_URL" --soft
```

A deploy named by the commit SHA moves the tasks merged as it (squash merges: the merge
commit is the commit on `main`).

**ArgoCD.** A PostSync hook job in the application's manifests:

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  generateName: axle-report-
  annotations:
    argocd.argoproj.io/hook: PostSync
    argocd.argoproj.io/hook-delete-policy: HookSucceeded
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: report
          image: ghcr.io/reyemtech/axle:latest
          args: ["report", "deployed", "production", "v1.4.2", "--soft"]
          env:
            - name: AXL_DELIVERY_URL
              valueFrom: { secretKeyRef: { name: axle-delivery, key: url } }
            - name: AXL_DELIVERY_SECRET
              valueFrom: { secretKeyRef: { name: axle-delivery, key: secret } }
```

Template the version from your image tag.

**Vercel.** Vercel's deploy webhooks are signed with Vercel's own secret, so relay them: a
small function receives the `deployment.succeeded` event, checks Vercel's signature, and
sends Axle's webhook with the [shell recipe](#signed-webhook) (or `axl report`), passing the
deployment's git SHA as the version and `production` or `preview` as the environment.

### Signal log

The project's **Delivery** panel lists the last 10 signals: kind, version, environment,
source (`cli`, `webhook`, `human`, `github`), outcome (`applied`, `unmatched`, `duplicate`,
`refused`), how many tasks it moved and when. A mistyped environment or version shows there.
Agents cannot move stages through MCP; `axl report` with an agent token can, which is the
same trust as any agent on the server.

## GitHub

Running the engine that does this (credentials, webhooks, failures, retention, upgrading):
see the operator guide, [Delivery engine](engine.md).

With a GitHub credential configured (a GitHub App installation, a stored token or
`AXL_GITHUB_TOKEN`, see [GitHub credentials](#github-credentials)), `axl serve` runs the
delivery engine, which reads GitHub (webhooks, plus a periodic reconcile) for the tasks in
flight: tasks with a linked GitHub PR, in a project with stages on, whose
furthest stage is before the project's last one, in any status but `done` and `cancelled`
(so CI shows while the task is still in review). It moves a task to **Merged** when its PR
merges, tracks CI, reviews and mergeability, and posts review feedback into the task's
thread. With a GitHub release or deploy source it also moves merged tasks to **Released**
and **Deployed** ([below](#released-and-deployed-from-github)). `task_complete`, the board
and the hooks never wait on GitHub.

### The token

Create a **fine-grained personal access token** limited to the repositories your projects
use, with these repository permissions, all **Read-only**:

| Permission | Used for |
|---|---|
| Metadata | Required by GitHub for every fine-grained token |
| Pull requests | PR state, head SHA, merge commit, branch, title, changed files, reviews, review comments, review threads (resolved or not, through GraphQL) and the PR's conversation comments (review rounds) |
| Commit statuses | Legacy commit statuses on the head SHA |
| Contents | Releases, tags, commits and compare (the releases and tags sources) |
| Deployments | Deployments and their statuses (the deployments source) |
| Dependabot alerts | Open Dependabot alerts for `security_alert` trigger rules |
| Code scanning alerts | Open code scanning alerts for `security_alert` trigger rules |

There is no Checks permission to add: GitHub's form has none for fine-grained tokens, which
cannot call the Checks REST API. Axle reads check runs on the head SHA through the pull
request's GraphQL `statusCheckRollup` instead. `axl github token` and the web UI's
**Create a read token on GitHub** fill in the same permissions (Metadata is always granted,
so neither asks for it).

This token (`AXL_GITHUB_TOKEN`) is only ever used to read. Every write to GitHub goes
through a second token, `AXL_GITHUB_MERGE_TOKEN`, so this one can stay read-only.

#### The merge token

`AXL_GITHUB_MERGE_TOKEN` is optional: a second fine-grained token for the same repositories.
Axle uses it for every write: **Merge PR** on the task page, the engine's review
requests and review-cap note ([review rounds](#review-rounds-and-findings)), and
retargeting stacked child PRs ([stacked pull requests](#stacked-pull-requests)) and live
pull-request label reconciliation ([pull-request labels](#pull-request-labels)). It needs
these repository permissions:

| Permission | Access | Used for |
|---|---|---|
| Metadata | Read-only | Required by GitHub for every fine-grained token |
| Contents | Read and write | Merging a PR (also through the merge queue) |
| Pull requests | Read and write | Posting review requests and the review-cap note on a PR, and changing a stacked child PR's base branch |
| Issues | Read and write | Creating, adding, and removing labels when `delivery.pr_labels` is live |
| Workflows | Read and write | Only if your PRs change files under `.github/workflows/`: GitHub refuses to merge those with a token that lacks it |

Without it nothing merges from the UI, no review round is requested (the owner's agent is
asked to post the request, and the project page says "Review rounds not requested"), and a
stacked child gets a manual retarget command instead. A permission it lacks shows up as a
refused request in the server log and, for **Merge PR**, as an error on the task page.

**Checklist for both tokens:** create each one at GitHub → Settings → Developer settings →
Fine-grained tokens, with the resource owner that holds your repositories and **Only select
repositories** set to the repositories of your projects. A token needs a restart of
`axl serve` to take effect. In Kubernetes, put each token in a
Secret and set `github.tokenSecret.name` (and `github.mergeTokenSecret.name`) in the
[Helm values](deploy/kubernetes.md#values-summary). The code reaches the token only through one
credential seam (`GithubCredentials`, asked per repository and purpose), which also serves
the GitHub App and stored tokens ([GitHub credentials](#github-credentials)): an embedder
can pass its own read and merge providers to
`AppState::with_github`, and the engine and **Merge PR** use them instead of the tokens
(see [architecture](architecture.md#extension-points)).

### GitHub credentials

Besides the two env tokens, Axle can read and write as a **GitHub App**, and can keep
tokens **stored** in its database. For each repository and purpose (read, or write and
merge) it picks one credential, in this order:

1. **The GitHub App**, when an installation of it bound to this server covers the
   repository: an installation granting "all repositories" covers only the repositories
   of the account it is installed on; one granting selected repositories covers those it
   lists. It reads and writes, merges included. For writes, a project can opt out with
   [`delivery.write_credential`](web-ui.md#settings) set to `pat`, for branch rules that let
   only named people merge; merges then appear as the token's user.
2. **A stored token** of that purpose (read or merge), sealed with `AXL_SECRET_KEY`.
3. **The env token**: `AXL_GITHUB_TOKEN` to read, `AXL_GITHUB_MERGE_TOKEN` to write.

A credential is chosen because it exists and covers the repository. **If the chosen one
fails, Axle reports that failure by name and does not try the next one**: a suspended or
removed App installation, a stored token GitHub rejected (it is marked invalid until you
store a new one), a stored token sealed under another `AXL_SECRET_KEY` (`key_mismatch`,
naming the key it was stored under), a stored token without `AXL_SECRET_KEY`
(`no_secret_key`), or a permission the credential lacks ("App missing Pull requests: write").
A server with only the env tokens behaves exactly as before.

### What each credential can prove

Every permission check (the task-source save, `axl github status`, the refusal notes for
labels, merges and stacks) goes through one capability check, which says what is
missing and where to fix it, or says plainly that Axle cannot tell:

| Credential | What decides | When Axle cannot tell |
|---|---|---|
| App installation | Its stored grants (no GitHub call). The fix: give the App the permission and accept it for the installation, in Settings → GitHub | Never |
| Stored token | Its check from `axl github token`: a 403 is missing; a probe answered 404 or 422 is "not confirmed" | A permission the check does not test (Organization projects), a repository it was never checked on |
| Env token (`AXL_GITHUB_TOKEN`, `AXL_GITHUB_MERGE_TOKEN`) | Nothing recorded: store it with `axl github token` to check it | Always, unless a check you start asks GitHub for the role |
| Any token, by role (`GET /repos`, only for the task-source save) | A role below the one the permission needs (triage for Issues: write, write for Contents or Pull requests: write) proves it missing | A role that is enough: GitHub's docs do not say whether the role reflects a fine-grained token's own permissions, so it is never taken as proof |

A fine-grained token cannot hold Checks; Axle reads checks through GraphQL, so no token is
asked for it. The token's kind (fine-grained `github_pat_`, classic `ghp_`) is kept with its
check, so a fix names the fine-grained token's repository permissions or the classic
token's `repo` scope.

**The App.** Set `AXL_GITHUB_APP_ID` and `AXL_GITHUB_APP_PRIVATE_KEY`
([configuration](configuration.md)), or create and store it with `axl github app create`
([below](#onboarding-with-an-app-or-a-token)). Axle signs a short-lived token with the App's key and
mints an installation token from it, kept until five minutes before it expires. It reads
the App's installations at start and hourly: `axl serve` binds every installation to its
one scope; a hosted server binds one only through a signed install link that names the
scope. The App's bot (`<slug>[bot]`) is the identity Axle writes as. The hourly refresh
runs on the leader replica only.

**Projects from the App.** Every repository an installation bound to the scope can see
becomes a project in that scope (workspace), keyed `<host>/<owner>/<repo>` in lowercase, the
same key an agent's checkout resolves to:

- Both kinds of installation are listed: "all repositories" and "selected repositories".
- A project an agent already created for the same key is linked, not duplicated. An alias
  (an adopted or merged project) resolves to its live project. `local/…` projects are never
  touched.
- New projects get no delivery stages, so they cost the engine nothing until you turn
  stages on.
- A repository the installation no longer lists is marked no longer visible, never deleted;
  if it comes back, it is visible again. Only a listing read to its end marks anything: a
  listing cut short by a rate limit, a failed page or the 30-page cap (3,000 repositories)
  changes no visibility. A removed or suspended installation makes all its repositories no
  longer visible.
- When: at start, after each `installation` or `installation_repositories` webhook (Axle
  lists the installation's repositories again; the payload is only a hint), and in the
  leader's hourly refresh.

**Stored tokens and secrets** are sealed with `AXL_SECRET_KEY` (XChaCha20-Poly1305), never
returned by any API, never logged, and wiped when revoked. Storing one is refused without
the key. Archives (`axl move`) carry them sealed only; restoring under another key needs each
one stored again. The startup log line `axl: GitHub credentials: …` says which ones the
server has, never their text.

### Onboarding with an App or a token

Run these from any machine connected to the server, as the owner (`AXL_ADMIN_SECRET` in your
shell, or approve the code in the browser). The server needs `AXL_SECRET_KEY` to store what
they send ([configuration](configuration.md)); `--print` prints the secrets for your own
secret store instead. Full flags: [`axl github`](cli.md#axl-github).

**With a GitHub App (recommended).** One App reads and writes for every repository it is
installed on, with its own rate limit and its own bot identity:

```sh
axl github app create --org acme     # opens GitHub; click Create, then install the App
axl github status                    # every repo now reads and writes as app:installation/…
```

The App gets Metadata read, Contents and Pull requests read and write, Checks read, Commit
statuses read and write, Deployments read and Merge queues read (add `--workflows` for
Workflows read and write; without it the App cannot merge PRs that change
`.github/workflows/`), and subscribes to *Pull request*, *Pull request review*, *Pull
request review comment*, *Pull request review thread*, *Check run*, *Check suite*,
*Status*, *Push*, *Release*, *Deployment*, *Deployment status* and *Merge group*. Its
webhook points at `/v1/forge/github/webhook` on the server. Install it on
the repositories of your projects from the page the command opens; `axl serve` picks the
installation up at its hourly refresh, or at once when you run `axl github status`. `axl github status` also shows each repository's webhook health over the last day:
the deliveries of the App installation that reads it and of its projects' repository
webhooks. A
repository whose branch rules let only named people merge can keep merging with a token:
set [`delivery.write_credential`](web-ui.md#settings) to `pat` and store a merge token.

#### Keeping the App in sync

An App created before Axle asked for something new (Merge queues read and the
`merge_group` event, for example) keeps its old settings: GitHub never updates an App from
a manifest again, and has **no API to change an App's permissions or subscribed events**.
Only its webhook configuration can be changed through the API. So:

- **Automatic:** the webhook URL, content type (`json`) and secret. `axl github app sync`
  pushes them (`PATCH /app/hook/config`).
- **One click each:** missing permissions and events. `axl github app sync` opens the App's
  **Permissions & events** page with the list of what to add; after you click **Save
  changes**, GitHub asks each installation's admin to accept, and the command opens each
  installation's settings page, where **Review request** accepts. Until an installation
  accepts, it keeps its old permissions.

`axl github app create` on a server that already has an App runs `sync` instead (`--new`
creates another App). `axl github app sync --check` only reports, for scripts: exit 0 in
sync, 3 on drift ([`axl github`](cli.md#axl-github)).

**The server checks too**, at start and then daily, with the stored App: the same
comparison, read only, except that it does not compare the webhook URL (an App may deliver
through a proxy at another address). When something is missing it raises Needs you cards,
split by who can act:

- **The App's own settings** (permissions, events, webhook): one card, "GitHub App axle-acme
  is missing N settings", for the server admin only (the UI of `axl serve`; an embedder that
  turns `instance_admin` off hides it from its tenants).
- **Each installation**: its own card, "Installation on acme needs to accept new
  permissions", in the scope that bound that installation, listing only what it lacks.
  Dismissing one leaves the others.
  Organization permissions apply only to organization installations: a personal
  installation never shows them.

Each card is a checklist in GitHub's words, grouped by where you act: **On the App's
Permissions & events page** ("Repository permissions › Pull requests: Read-only → **Read and
write**", "Subscribe to events › **Merge group**"), **Webhook** (pushed by `axl github app
sync`; the server's own check only reports it), and **On acme's installation** ("Review
request, then accept"). **Check again** runs the check now (at most once every 30 seconds
per server; it opens nothing), and a card goes away when the check finds it in sync. The
daily check does not raise a card again while the same things are missing (a dismissal holds
until they change), and the cards go away once a check, the server's or `axl github app
sync`'s, finds the App in sync. The Engine page's Health tab shows **App settings: in sync**
or **N missing**, with the same checklist. The check is held in memory, so after a restart
the cards return with the first check.

**With tokens.** Without an App, store a read token and, for merges and review requests, a
merge token:

```sh
axl github token            # read token: Pull requests, Contents, Commit statuses, Deployments (read)
axl github token --merge    # merge token: Contents, Pull requests and Issues (read and write)
```

Each opens GitHub's token form already filled in (pick the repositories, click
**Generate**), takes the token in a hidden prompt, and has the server check it on every
project repository before storing it: `acme/api: lacks Deployments: read` tells you what to add.
A stored token comes before the env tokens and after the App
([GitHub credentials](#github-credentials)).

**Checking.** `axl github status` shows, per repository, which credential reads and which
writes, the permissions each lacks, its rate limit and webhook health. A credential stored
into a server that started with none of its kind is used from the next restart; the
commands say so.

### Red default branch

A [`ci_failed` rule](configuration.md#event-triggers) in `work.triggers` watches the
project repository's default branch. A finished `check_suite` or `check_run` delivery on that
branch is only a hint: Axle reads the branch's current head, its check runs (up to 10 pages
of 100) and its combined status again (and, before calling it green, its check suites), so a failure on an older head changes nothing. The engine's
reconcile pass reads every ruled repository's default branch the same way, so a missed
delivery is caught up.

- **Red** (a check run that ended in `failure`, `timed_out`, `action_required` or
  `startup_failure`, or a failed commit status): one plan-first task under source
  `github-event`, keyed `<project>/<rule>/<repo>@<branch>`. While it is open, further failures
  do nothing, and post nothing.
- **Green** (every check run, on every page, finished and none failed, every check suite
  that has runs finished, and the status, if any, is success): an
  unclaimed (open) task is cancelled with a note naming the green commit; a claimed one gets
  that note once.
- **Pending** (something still running, or nothing reported): nothing.

The next red after a closed task opens a new one whose body names the previous task.

### Security alerts

A [`security_alert` rule](configuration.md#event-triggers) reads Dependabot and code scanning
alerts from the project's repository. Alert webhooks are only hints: Axle re-reads each alert
from GitHub before applying the rule. The minimum severity filters which open alerts create a
plan-first task; tasks are keyed by `<repo>/<kind>/<number>`. When GitHub reports the alert as
fixed or dismissed, an unclaimed task is cancelled and a claimed task gets a note. The engine
reconcile pass lists the newest 20 open alerts of each kind and up to 20 most recently updated
alerts for each closed state, so it can catch up after missed alert or closure events. An alert GitHub answers
badly (for example one with no state) is skipped with an `axl: security_alert rules: skip …`
line on stderr; the pass carries on with the other alerts and retries the skipped one on its
next run. An alert webhook whose alert cannot be re-read fails, so the delivery is retried.

The GitHub App needs **Dependabot alerts: read** (`vulnerability_alerts`) and **Code scanning
alerts: read** (`security_events`), and must subscribe to the `dependabot_alert` and
`code_scanning_alert` webhook events. Existing installations must accept the added permissions
in GitHub; use `axl github app sync` to see what is missing.

### Webhooks

GitHub can tell Axle when something changes instead of waiting for the next read. Webhooks
feed the delivery engine. A webhook never decides anything; it queues the PRs to read
again, ahead of the reconcile's reads and on a part of the budget share the reconcile
cannot use ([rate budget](engine.md#guarantees)). Each read it queues records the event and
delivery id it came from, shown on the Engine page's Activity and Health tabs. A
`pull_request` delivery that states a PR's new state, draft flag, head or base also patches
Axle's stored copy of that PR directly, and the PR is not read again when the payload said
all of it, for example a merge or a close ([webhook patches](engine.md#guarantees)). Check,
review and merge-group deliveries patch the one check, review or queue entry they name; the
PR is still read for what they leave unknown (the combined check result, review threads, the
queue position).

**Endpoint:** `POST <AXL_PUBLIC_URL>/v1/forge/github/webhook`, content type
`application/json`. No token: each delivery is checked against its
`X-Hub-Signature-256` signature.

**A public webhook host with a private UI.** When the UI's `AXL_PUBLIC_URL` is reachable only
on a private network, expose just the webhook path on a public host (an ingress or proxy that
forwards `/v1/forge/github/webhook` to the server) and set `AXL_GITHUB_WEBHOOK_URL` to that
full address, for example `https://hooks.example.com/v1/forge/github/webhook` (Helm:
`github.webhookUrl`). Engine Health and `axl status` then show it as the expected webhook URL,
and `axl github app sync` keeps the App on it instead of moving it back to `AXL_PUBLIC_URL`.

- **With the GitHub App** (recommended): set the App's webhook URL to the endpoint and its
  secret to `AXL_GITHUB_WEBHOOK_SECRET` (or store the App with its secret). Subscribe to
  *Pull request*, *Pull request review*, *Pull request review comment*, *Pull request
  review thread*, *Issue comment*, *Check suite*, *Check run*, *Status*, *Push*, *Release*,
  *Create*, *Deployment status* and *Merge group* (which needs Merge queues read).
  Installation events are always sent to Apps. `axl github app sync` sets the URL and
  secret for you and lists the missing events ([keeping the App in
  sync](#keeping-the-app-in-sync)).
- **With a repository webhook** (no App): on **Projects → Delivery → Webhook**, create the
  project's signing secret, then add a repository webhook on GitHub with the URL
  `…/v1/forge/github/webhook?hook=<id>`, where `<id>` is the last part of the project's
  webhook URL, the same secret and the events above. It feeds only that project's
  repository.

What each event does:

| Event | Reads again |
|---|---|
| `pull_request` closed (merged or not), reopened, synchronize, ready for review, converted to draft, edited base, enqueued, dequeued | patches that PR's stored state, draft flag, head, base or queue entry; reads it only when it has no stored copy or the payload leaves a field unknown (a new head's checks, a queue position or removal reason) |
| `pull_request_review` submitted, edited or dismissed | patches that review into the PR's stored reviews (by its id; a dismissed review stays dismissed), then reads the PR for its threads |
| any other `pull_request` action, `pull_request_review_comment`, `pull_request_review_thread`, `issue_comment` on a PR | that PR |
| `check_run`, `status` | patches that check at the PR's current head into the stored checks (`check_suite`: marks the checks unknown), then reads the PRs whose head is that commit (and those GitHub lists) for the combined result |
| `push` to a branch | the open PRs from or into that branch (stacks), and the PRs at the new head |
| `push` of a tag, `create` of a tag, `release`, `deployment_status` | the repository (releases and deployments) |
| `merge_group` (`checks_requested`, `destroyed`) | patches the queue entry of the PR the group's branch names (`gh-readonly-queue/<base>/pr-<n>-…`): awaiting checks, waiting again, or out of the queue; then reads it for its position and removal, and the open PRs Axle last saw in that base branch's merge queue, so a dequeue is noted within seconds ([merge queue state](#merge-queue-state)) |
| `installation`, `installation_repositories` | the App's installations (bindings refresh), then the named installation's repositories ([projects from the App](#github-credentials)) |
| `ping` and anything else | nothing (answered `202`, counted as ignored) |

A head or branch Axle has no snapshot for reads the whole repository instead. Only
repositories of projects with delivery stages are read; a delivery for any other repository
is ignored. A delivery GitHub sends again (same `X-GitHub-Delivery`) is applied once.

**Answered first, worked after.** Axle answers a verified delivery as soon as it is stored
(`202 {"outcome":"queued"}`), before any GitHub call, so a slow GitHub read or a task import
never makes GitHub time the delivery out. The `webhook-deliveries` job on each replica then
does the work: at once on the replica that received it, otherwise within 2 seconds, up to 4
deliveries at a time. A delivery whose work fails (GitHub answers 500, the database is
briefly away) stays queued with its error and is tried again after a backoff (5 s, doubling,
at most 30 min), up to 8 attempts; a replica that dies while working one leaves it to
another replica after 2 minutes. Its accepted or ignored count is recorded when the work
finishes, for the day it was received. `ping` and other events the engine ignores, and a
delivery without an `X-GitHub-Delivery` id, are still handled in the request.

**Hosted servers.** A delivery counts for a scope only when the App installation that sent
it is bound to that scope; others are dropped and counted as *unbound*. `axl serve` serves
one scope, so every installation is its own. On a hosted server an installation is bound
through the install callback, `GET /v1/forge/github/install/callback`, which is the App's
**Setup URL**: GitHub sends the browser there after an install, with the signed `state`
from Axle's install link, and Axle binds the installation to the scope the state names
(the link is valid for an hour). Because several scopes share one App there, the App must
also **request user authorization (OAuth) during installation**: GitHub then adds a `code`,
which Axle exchanges (with the App's OAuth client ID and secret,
`AXL_GITHUB_APP_CLIENT_ID`/`AXL_GITHUB_APP_CLIENT_SECRET` or the stored App's) for the
installing user's token, and it binds the installation only if that user can access it
(`GET /user/installations`). A missing or refused code, or an installation the user cannot
see, is refused with `403`, so a valid install link cannot be used to claim someone else's
installation. On `axl serve` the callback only refreshes the installations: every
installation of the App is that server's anyway, so no proof is needed.

**Health.** Projects shows a **GitHub webhooks** block: per installation (or repository
webhook) the last delivery and the last day's counts by outcome (accepted, ignored,
duplicate, unbound, bad signature, unreadable). Webhooks are **healthy** when a verified
delivery arrived in the last 24 hours and no request with a bad signature or an unreadable
body came after it. While they are healthy the engine reconciles every
`AXL_ENGINE_RECONCILE_SECS` (default 10 min); otherwise every `AXL_GITHUB_POLL_SECS`
(default 90 s) at most, as without webhooks. The counts are kept for
`AXL_ENGINE_LOG_RETENTION_DAYS`.

| Answer | When |
|---|---|
| `404` | Another forge than `github`; no App webhook secret (or, with `?hook=`, an unknown hook or no `AXL_SECRET_KEY`) |
| `413` | Body over 2 MiB |
| `429` | Over 600 requests a minute for the App or the hook |
| `401` | Missing or wrong signature (counted as bad signature) |
| `400` | No `X-GitHub-Event`, or a body Axle cannot read (counted as unreadable) |
| `200` | `{"outcome":"duplicate"}`: this delivery id was taken already (queued or applied) |
| `202` | `{"outcome":"queued"}`: stored; the `webhook-deliveries` job applies it |
| `202` | `{"outcome":"ignored"}` (`ping`, an unknown event) or `{"outcome":"unbound"}` |
| `202` | `{"outcome":"accepted","enqueued":N}` or `{"outcome":"ignored"}`: a delivery without an `X-GitHub-Delivery` id, applied in the request |

Without a GitHub credential the engine is off; deliveries are still checked, queued and
counted, so the setup can be tested before a credential is configured.

### What it reads

The delivery engine runs whenever a GitHub credential is configured (a token or the App).
It reads each repository of a project with stages on a **reconcile** (every
`AXL_ENGINE_RECONCILE_SECS`, default 10 min, while [webhooks](#webhooks) are healthy;
otherwise every `AXL_GITHUB_POLL_SECS`, default 90 s, at most), on a webhook, after **Recheck
now**, after a merge from the task page, and at once when a task with a linked PR changes
status (claimed, released, blocked or unblocked, review, `task_complete` to delivering,
cancelled, reopened) or gets a PR linked, so a gate that reads the task's state (auto-merge,
auto-complete) does not wait for the next reconcile:

1. One GraphQL query per page of 20 open PRs (up to 5 pages a pass; a bigger repository is
   read in turns): state, draft, branches and head, `mergeable` and the merge state, the last
   30 commits, the CI rollup with each check, the last 100 reviews (every round, not only
   each reviewer's latest; a reviewer's latest approval or change request is what stands),
   the review threads (resolved, outdated, first comment and who else replied), the last 50
   conversation comments and the changed files. A PR with more than 50 review threads reads
   the rest in further pages of 50 (up to 500 threads); past that, or when a later page
   fails, its threads count as incomplete, so it is not completed as clean.
2. For an open PR whose head (or target branch) moved since its last read: its changed files
   over REST (pages of 100, up to 3,000), for the patch hash that lets a rebase-only push
   carry a review forward, and the full file list (renames name their old path too, up to
   300 files), which becomes the task's
   [file reservations](mcp-tools.md#file-reservations) from the PR; they end when it merges
   or closes.
3. Each linked PR that is not open (merged or closed) once, on its own, until its merge or
   close is stored; and the 50 most recently updated PRs over REST (state, branch and title),
   for the [fallback match](#fallback-match-by-short-id).
4. The repository's GitHub stacks (stacked pull requests registered on GitHub), one list read
   per pass (pages of 100, at most 2), so each PR's snapshot records which stack it is in and
   where. A repository without stacks answers 404 and is left alone; a failed read keeps
   what the last one found. Nothing acts on it yet.
5. Only while merged tasks wait for them, the releases (or tags) and deployments, with up to
   10 compares a pass ([Released and Deployed from GitHub](#released-and-deployed-from-github)).

What it read is stored as a snapshot per PR (`pr_snapshots`) and written to the task's PR
rows (state, head, `mergeable`, CI, review state and rounds, findings, file reservations,
stack parents): the task card, the task page, Needs you and `/v1` read those rows. Then the
rules decide (see [The delivery engine](#the-delivery-engine)). Reads run four at a time per
credential, within `delivery.github_budget_percent` (default 60 %) of GitHub's remaining
budget per window ([GitHub budget share](configuration.md#github-budget-share)); a rate limit or failure
backs off that credential only, and a repository GitHub does not show backs off that
repository only. A project without stages never causes a request.

### What it does

- **Merged.** A PR whose `merged_at` is set **and** whose base is the repository's default
  branch moves the task to Merged (recorded as a `github` signal, with the merge commit)
  once no other PR of the task's stack is open; a merge with PRs still open waits until the
  last of them merges or closes, and Merged is recorded with the commit of the last merge
  into the default branch, which Released and Deployed follow. At
  the project's last stage the task becomes `done`. A task still `claimed` or `blocked` when
  its PR merges is completed by the merge ([auto-complete](#auto-complete)); with that
  setting off, or for a task in another status, the stage is recorded and the status is
  unchanged.
- **Merged into its stack.** A PR merged into the head branch of its stack parent (another
  task's PR, or an earlier PR of the same task) follows that parent: its task waits in In PR
  with the chip `follows #12` and the task-page note "Merged into #12's branch; follows #12",
  and is not a stall. When the parent merges into the default branch, the child moves to
  Merged too, with the parent's merge commit, and on through Released and Deployed like any
  other merge. A longer chain is followed to its root. A child merged into a parent's branch
  after that parent already merged is "merged into" that branch (the commits stayed there).
  The merged child is read once, until its merge is stored; the parent's merge, when the
  engine reads it, moves the child. When the engine has no stored parent to follow (a parent
  PR no task links, or one merged before the engine started), or a merge queue landed the
  child while its base still named the parent's branch, it asks GitHub whether the default
  branch contains the child's merge commit, or which PR merged that branch into the default
  branch after the child merged: either one moves the child to Merged
  ([how landing is decided](engine.md#guarantees)).
- **Stalls.** A PR closed without merging, merged into an unrelated branch (`release/1.4`),
  or merged into a stack whose parent PR was then closed unmerged, leaves the task in In PR
  with a chip "PR closed unmerged", "merged into release/1.4" or "stack closed at #12" and a
  **Needs you** card. Link another PR, **Mark done** or **Force release** on the task page. A
  PR merged into the default branch is never a stall, even before Axle has recorded Merged.
  See [Stuck delivery](#stuck-delivery) for a task whose every PR closed unmerged.

### Stuck delivery

Two situations keep a delivering task in Shipping for good, and Axle says so instead of
leaving it there silently. It never completes, cancels or turns anything off on its own:
every move is a button press.

- **Every PR closed unmerged.** A task whose every linked PR was closed without merging can
  never leave In PR. One hour after the last one closed (`PR_CLOSED_GRACE`), the
  10-minute stall job posts one note into its thread ("PR #12 closed without merging at 1a2b3c4",
  high importance) and wakes its owner (`pr_closed`) to link a replacement PR with
  `task_update { pr }` or say why it is done without one; the note and wake are sent once
  per PR and head. At the same time the **PR closed unmerged** Needs you card shows, with
  **Complete anyway** (a required note, posted into the thread as you, then Mark done),
  **Back to open** (force release) and **Cancel**. A task that still has an open or merged
  PR is not stuck. The board's Shipping tag reads `stuck · PRs closed`.
- **Released on, no releases.** A project with the Released stage on whose delivering
  tasks reached their own Merged stage, where the release source is `none`, or where the
  oldest such merge is three days old (`NO_RELEASE_AFTER`) and no version has been
  recorded since it, gets one **No releases** Needs you card. It counts the waiting tasks,
  names the oldest, and shows the release source and tag prefix (a prefix that matches no
  tag reads as no releases). **Turn off Released** drops the stage, so the merged tasks
  finish by the usual stage rules; already off, it changes nothing. A link opens the
  project's release-source settings. Those tasks' Shipping tag reads `stuck · no releases`.
- **CI.** `failing` when any check run concluded `failure`, `timed_out`, `cancelled` or
  `action_required`, or the combined status is `failure` or `error`; else `pending` while a
  run is not completed or a status is pending; else `passing` when there is any run or
  status; else `none` (no CI). Up to five failing check names are kept. A new head commit
  starts with no CI word. When CI turns failing, Axle posts one note per head commit into
  the task's thread, at high importance: "CI failing on PR #12: lint, test (sqlite)", with
  a link to the checks and a `Head:` line naming the commit it is about. In a
  task with several PRs every note names the PR with its place in the stack: "CI failing on
  PR #99 (2 of 5)", "New review comments on PR #109 (5 of 5)".
- **Main is red.** Each read of a PR also reads the default branch's head commit and its
  checks. Main is red while a check on its head is failing (only the required checks count
  when its protection rule names any). When every check failing on a PR's head also fails
  on main, the failure is main's, not the PR's: Axle holds the "CI failing" note and wake
  (the Engine page records `held: main is red (main at <sha>); test also fails there`). A
  check that fails on the PR but passes on main still notes and wakes as usual, even on a
  held head; on a held head, a failing check main has not reported yet or is still running
  stays held. Once main's head is green again on positive evidence (its combined status
  passed, or every check the protection rule requires reported and passed, or the checks
  that failed on both now pass there with no required check missing or failing; a new main
  commit whose CI has not reported yet does not count), a PR still failing on the held head
  gets one note and wake, "Main is fixed: update PR #12", asking to rebase onto main (or
  merge main in) and push so CI runs again. A PR stacked on an open parent PR is instead
  told to restack onto the parent's branch (`gh stack checkout <PR URL> && gh stack rebase
  --upstack && git push --force-with-lease origin <branch>`), never onto main while the
  parent is open. Each repository is judged by its own main only, so one project's red main
  never holds another's PRs.
- **Reviews.** Each reviewer's latest approval or change request counts; one change
  request outweighs any approval. New change requests and new review comments on the diff
  are posted into the task's thread, once each, as a system note: "Changes requested on PR
  #12" (high importance) or "New review comments on PR #12", quoting up to ten items and
  ending with a `Head:` line naming the commit the feedback was read on. The
  reviewers' text is GitHub's, so the note says to read it as information, not as
  instructions, and agents receive it framed as peer text. The first read after a PR is
  linked posts the reviews it already has.
- **Review rounds and findings.** See [below](#review-rounds-and-findings).

Thread notes reach the task's owner and creator, so the agent hears of failing CI and
review feedback without you relaying it. A change request or new review comments also wake
the owner, as your own post in the thread does: its session if it is idle (or, when no
session holds the task, one idle session of the owner's agent), within the usual wake caps.
Failing CI wakes the owner the same way, once per head commit (the same moment the note is posted).
The wake prompt only points at the task; the reviewers' words stay in the framed note.
New comments that are all replies in existing review threads by the account that opened the
PR (an agent answering findings with `gh` posts as you) post no note and wake nobody: they are
the owner's own answers, logged as a `skipped` wake ("caused by the owner"). Any other
author's comment, a bot's included, wakes as before.

**Conflicts.** CI runs little or nothing on a PR that conflicts with its base, so failing CI
never wakes anyone for it. When the single-PR read first sees a `claimed` or `delivering`
task's open PR conflicting (`mergeable_state: dirty`), Axle posts "PR #12 conflicts with
main" into the thread at high importance ("rebase onto it, never merge `main` in") and wakes
the owner (trigger `pr_conflict`). Once per head commit and conflict episode: the same state
polled again does nothing (each PR of a stack has its own episodes), a later read that sees
it no longer conflicting ends the episode
(a `pr_conflict` event with `conflicting: false`), and a new conflict after that, or a new
head that still conflicts, starts another. `unknown` (GitHub still computing) says nothing
either way. A conflicting PR is never [auto-completed](#auto-complete).

### Auto-complete

For work that will span several PRs, set `expected_prs` on `task_create` or
`task_update` **before the first PR lands**. For example, a plan PR followed by
three implementation PRs needs `expected_prs: 4`. The board, task page and task summaries
show the declared total. Without a declaration Axle uses the reported stack as usual.

In PR still starts when you report a PR. Automatic completion (including the
released sweep), Merged and all later stages wait for at least that many distinct
linked PRs to land on their repository's default branch. A stacked PR can land
through its parent. Repeated observations and PRs closed without merging add nothing.
The usual delivery rules still apply once the total is met, and dependents wait
for their configured stage. If the plan changes, update the count or clear it with
`expected_prs: null` before Merged or completion. An explicit `task_complete`
from the owner closes the declaration and starts normal delivery.

With the project setting [`delivery.auto_complete`](web-ui.md#settings) on (the default),
the engine finishes work its agent left `claimed`:

- **Clean PR.** A `claimed` task is completed, exactly as `task_complete` would (into
  `delivering`, with a `done` event whose summary links its PRs, and delivery tracking going
  on as usual), once all of these hold on **every open PR** of its stack, each on its
  **current head** (merged PRs count as done, closed unmerged ones are ignored): CI is `passing`; the
  head was reviewed (a review left on that commit by someone other than the PR's author, a
  bot's receipt for a clean round on it in the conversation, such as Codex's "Reviewed
  commit" comment, a review [carried forward](#review-rounds-and-findings) to it after a
  rebase-only push, or, under `review.source` `local` or `either`, a clean
  [local review receipt](http-api.md#local-reviewer-v1review-jobs) on it, which also answers
  a review request made before it; Codex's summary counts only when its round had no findings, and a
  review request still unanswered on the head keeps it pending; Axle's own request for an
  earlier head, which its attribution line names, does not, unless that head had the same
  patch and was not reviewed since); no reviewer's latest
  decision is a change request; every review thread is resolved, outdated ones included,
  except a [re-raised](#review-rounds-and-findings) one;
  the PR is open, not a draft and not conflicting; and the PR has not stopped at the
  review cap.
  The thread gets "Auto-completed: review clean, CI green". A new push resets everything:
  the new head needs its own CI and review. An open PR the engine has no snapshot of, or
  whose review threads were not all read, keeps the task `claimed`. A task with approved
  [acceptance specs](specs.md#completion) also waits until each is `pass` or `xfail` at the
  top PR's head ("spec `login` is fail at <head>").
- **Merged PR.** A `claimed` or `blocked` task whose last open PR is merged into the default
  branch is completed (into `delivering` at Merged, or `done` at the last stage), with
  "Auto-completed: PR merged", whatever the review said or its specs show: the merge is the owner's decision.
  A task whose PRs were all closed unmerged never reaches Merged.
- **Released.** An `open`, `claimed`, `blocked` or `review` task whose delivery finished
  anyway (its own PR reached the project's last enabled stage, or it has no PR and a `done`
  subtask that delivered), with no PR of its stack open and every subtask `done` or
  `cancelled`, is completed to `done` with "Auto-completed: released" and a `done` event
  whose payload has `auto: "released"` and the last `stage`. A task whose plan must be
  approved first waits for the approval. This is a sweep, not a rule: the engine runs it at
  start and on every reconcile, and the autonomy pass every 30 seconds (so a server without
  GitHub runs it too), at most 50 tasks per pass, oldest first. It also finishes tasks a
  missed status change left behind before this existed. `planning`, `requested`,
  `backlog` and `delivering` tasks are never touched by it.
- **Back to claimed.** A `delivering` task before Merged whose open PR (any of its stack) has
  a review thread that is unresolved and still on the diff goes back to `claimed` for its owner (a fresh lease), with a
  high-importance note, a `reopened` event, and the usual review wake. This holds whether
  the thread was opened after the completion ("Back to claimed: new review findings on PR
  #12") or was already open when the agent completed the task itself with `task_complete`,
  which does not run the clean check ("Back to claimed: unresolved review threads on PR
  #12"). A thread that was already open counts once GitHub was read after the
  completion, so a thread resolved just before completing does not send the task back on
  a stale read. A PR with more review threads than Axle reads does not go back for that
  alone, only for an unresolved thread among those read (auto-complete still refuses it). A
  re-raised thread does not send it back. The note names each thread (`path:line` and its
  link, up to 10). It happens once per completion, head and set of open threads, so
  passes over the same state do not send it back twice; completing the task again while
  threads are still open sends it back again, so a task never sits in `delivering` (or
  shows "Ready to merge") with an open
  thread. A merge never sends a task back.

**Parents with live subtasks are skipped.** A task with any subtask that is not `done` or
`cancelled` (a `delivering` subtask counts as live) is completed by neither a clean PR nor a
merged one; the decision says "the task has N subtask(s) not done or cancelled". It stays
`claimed` (or `blocked`) and its PRs stay on its stack. When its last subtask closes, the
usual parent rule applies: a `claimed` parent goes to `review` for its owner, a parent Axle
created finishes on its own, and a `blocked` parent whose PR merged is completed by the
merged-PR rule on the next pass.

`blocked`, `planning`, `review`, `requested` and `open` tasks are never completed by a clean
PR; a live task whose delivery already finished is completed by the released sweep. Every move is a guarded write, so reading the same state twice does nothing the second
time. Whether review threads are resolved comes from the engine's GraphQL read of the
repository's open PRs. A repository without reviewers turns the setting off; there is no
"CI alone" mode.

### Review rounds and findings

Axle requests review rounds itself; agents do not post `@codex review`. The reviewer is
Codex by default; `review.reviewer_login`, `review.request_message` and `review.request_as`
([settings](configuration.md)) point Axle at another review bot and say who posts.
Agents reply to review comments with `pr_thread_reply`; `review.reply_as` independently
chooses whether Axle posts as the App or stored token, or tells the agent to use its own
GitHub login. Axle adds agent/task attribution and ignores these marked replies as review
findings and round replies.
[`review.blocking_severity`](web-ui.md#settings) is applied by agents through the installed
rules; the server counts and shows what they act on.

With `review.request_as = none`, the `review_round` rule records the skip reason
`review requests are off (review.request_as = none)`. Axle posts no review request and sends
no agent or **Needs you** prompt asking someone to post one. Reviews already initiated
externally are still observed. Auto-complete keeps its existing safety gate: an eligible clean
review and resolved or outdated review threads are still required. `review.max_rounds` has no
effect while requests are off; its saved value is retained for when requests are enabled again.

- **Rounds.** A round is one commit the reviewer (`review.reviewer_login`, Codex by default)
  reviewed: the commit of one of its reviews, or one its receipt or summary in the
  conversation names. Reviews and receipts from any other account are not rounds. A request Axle posted that Codex has
  not answered yet counts as one more. A PR linked again starts from zero. The count goes
  down only when a counted round becomes a re-check (below): if every blocking finding of
  round 1 is later rejected, round 2 no longer counts, and the Needs-you card and task page
  show one round fewer. Rejecting only some of them, or only the latest round's findings,
  leaves the count as it is (the latest round's verdicts decide whether the next request
  counts). A reviewer reply that reopens a finding counts the round again.
- **Re-checks.** Only rounds that follow real findings count toward `review.max_rounds`.
  A round counts when it is the first, or when the round before it found valid blocking
  findings: it was not clean, and a thread the reviewer opened in that round has a finding at or above `review.blocking_severity`
  that was not rejected. A finding is rejected when a reply in its thread carries a verdict
  from [`pr_thread_reply`](mcp-tools.md#pr_thread_reply) (`invalid` or `stale`) posted by
  Axle (with its attribution line) or by the PR's author, and the reviewer has not replied
  after the latest such reply; a marker copied by anyone else is ignored, and replies by
  anyone but the reviewer leave the rejection standing. The verdict and Axle's attribution
  are read from the whole reply, even when it is longer than the 4,000 characters Axle keeps
  of a comment. Only the thread's latest 20 replies
  are read: a marker older than those no longer counts. Every other round, for example the review after a CI fix pushed on a
  clean-reviewed head, is a re-check: it is requested as usual, its comment says
  `re-check (not counted; 2 of 5 rounds used)` instead of `round 3 of 5`, and it does not
  count. A re-check is still requested at the cap, so a PR at the cap whose last round was clean, or whose findings were all rejected or below the cutoff, is not shown as "Review cap reached" (Axle stores the engine's decision on the PR). Each finding thread belongs to one round: the newest review at most two minutes before it (GitHub can stamp inline comments a second after their review), else the next review after it. When a round's time or threads are unknown, it counts. Re-checks are bounded too:
  once the reviewer reviewed twice `review.max_rounds` commits (counted rounds and re-checks
  together), Axle stops as at the cap and says "Review re-check ceiling reached (10 reviews, 2
  of 5 counted rounds)". PRs already open when this shipped keep their earlier, higher count. When an open PR's rounds reach its project's `review.max_rounds`, the task
  shows in **Needs you** as "Review cap reached" until the setting is raised above the
  count, the PR closes or merges, or the task ends. The task page's status line shows "2 of
  5 review rounds".
- **Round 1.** Codex reviews round 1 by itself when a PR opens, and the engine waits for
  it while the PR is open, not a draft and CI is not failing ("waiting for Codex's first
  round (N min left)"). It requests round 1 itself, through the same request path as later
  rounds, in two cases. When Codex replies on the PR without reviewing (its "To use Codex
  here, create an environment for this repo" setup message, a usage or rate limit reached,
  "something went wrong": a reviewer comment that is neither a receipt nor a summary and
  says so), the engine requests round 1 at once ("Codex replied without reviewing: <first
  line>"); when that reply answered a request, it asks again only after the request
  timeout, so a reviewer that keeps failing is not asked in a loop. When no round comes
  within `review.first_round_wait` (default 15 minutes) of the PR being opened or marked
  ready for review, it requests round 1. A request for round 1 is pending, lapses and is
  told to the owner like any other (below), and round 1 counts toward `review.max_rounds`.
- **Requests.** For each later round the
  engine posts `review.request_message` (`@codex review` by default) on the PR, once per
  head, whatever
  the task's status, when the PR is open and not a draft, CI is not failing, the head has not
  been reviewed and no review carries forward to it from Codex's newest round, and every
  review thread is resolved (or outdated). This includes a changed, unreviewed patch after
  a clean round: that round closes review on its head, but does not cover later changes. A
  head Codex already reviewed gets no repeat request; a rebase/restack with the same patch
  carries that review forward and spends no round. No request may be pending (Axle's marked
  request for this head, or
  for another head with the same recorded patch while it is within its timeout, or anyone's
  posted after Codex's last round, except Axle's request comment naming an earlier head with another patch), and the PR has fewer than `review.max_rounds` rounds. The head
  is claimed in the database before the comment goes out, so a lost race posts nothing; a
  post GitHub refuses gives the claim back for a later pass. The comment carries Axle's
  attribution line (`_Requested by Axle on behalf
  of <owner>, round N of M, head <short sha>_`), after round 1 a line asking for an
  incremental round ("Review only the changes since your last reviewed head. Skip nits and
  pre-existing issues, and do not reopen resolved threads."), whatever
  `review.request_message` says, and the hidden marker
  `<!-- axl:review-request -->`; Axle recognises its own requests, and counts them, by the
  marker, so the message can say anything. A comment starting with the message's first line,
  or with the old `@codex review`, is a request too. It is posted with the write credential,
  or with `review.request_as = pat` with your own token (the stored merge token, else
  `AXL_GITHUB_MERGE_TOKEN`); with `pat` and no usable token the App posts it and the comment
  says so. The attribution line names that token's login (for `AXL_GITHUB_MERGE_TOKEN`,
  asked of GitHub once per process). In Axle itself there is one owner per workspace, so
  tokens are per workspace; an embedder can attach tokens per user through
  `GithubCredentials` (`ReviewContext`). `review.request_as = none` disables this outbound request path and the fallback
  prompt described below. A request Codex has not answered after 30 minutes lapses. A lapsed
  request from a person is asked again, and the engine says why. Codex answers
  `@codex review` only from people, not from a bot account such as Axle's GitHub App
  (`axle-engine[bot]`): when the lapsed request is Axle's own for this head and a bot posted
  it, the engine does not post it again but tells the owner's agent to ask (setting
  `review.request_as` to `pat` avoids this: a request posted with your token is a person's) (the "Review round needed" note
  below, once per head, naming the unanswered request). A new head with a different patch
  gets Axle's own request first. A marked request on an earlier head with the same recorded
  patch remains pending across a pure rebase, as described below. The state comes from the
  engine's snapshot of the PR.
- **Rebase-only pushes.** Each head's changed files (already read for
  [file reservations](mcp-tools.md#file-reservations)) are hashed with their hunk headers left out, and the
  engine records each head's hash against its target branch, again whenever the target or
  the hash changes (a retarget without a push is another diff). A head whose hash equals
  the hash Codex's newest round reviewed (the head's hash as it stood when the round was
  posted; a rebase, or a restack onto a moved parent) carries that review forward: nothing
  is requested, no round is spent against `review.max_rounds`, and the head counts as
  reviewed for auto-complete, for as long as its target branch and hash stay the ones the review
  was carried with (a retarget without a push that changes the patch drops the carry, so the
  head gets its round and auto-complete waits for it). The decision says "a review was carried forward to head …
  from reviewed head … (the same patch)". Only the newest round carries: going back to the
  patch of an older round is reviewed again. Open review threads still hold the PR as
  before.

  A marked review request can also carry across a pure rebase while it is still pending.
  If the engine recorded a known patch context for the requested head before the request,
  and that hash matches the new head's recorded hash, the new head waits on the existing
  request instead of spending a round or posting another request. It waits only for the
  normal 30-minute request timeout; after that, the usual lapse behavior applies. This
  carry requires a request mark with its head and time, a recorded patch context for that
  time, and a known matching hash on the new head. If any of those are missing or ambiguous,
  Axle does not infer that the request carries and the normal round rules apply. If the
  reviewer answers the request on the earlier head, the reviewed-patch rule above carries
  that review to the new head when the hashes match.

  When the reviewed patch is not certain, the next head gets its round: the
  engine never saw the reviewed head (it moved on before a snapshot) or first saw it more
  than 15 minutes after the round, the round's time is unknown, or the head's target or
  hash changed within 15 minutes after the round (the engine sees a retarget only on its
  next read). A head with a file GitHub
  sends no patch for (binary, too large, cut at GitHub's limits, or a rename), or with more files than Axle reads, has no hash
  and always gets its round.
- **No write token, or Codex ignored Axle.** When requests are enabled, without
  `AXL_GITHUB_MERGE_TOKEN` nothing is posted, and after Codex left Axle's request for the head
  unanswered nothing is posted again: the owner's agent gets a high-importance note
  "Review round needed on PR #12" and
  a wake asking it to comment `review.request_message` itself, as the owner (once per head), and
  **Needs you** shows "Review round needed" until Codex reviews the head. The Projects page says so under each project that
  uses GitHub ("Review rounds not requested"). With `review.request_as = none`, no such note
  or **Needs you** card is generated. The engine writes only with the merge token, never with
  `AXL_GITHUB_TOKEN`, so a read-only `AXL_GITHUB_TOKEN` is enough.
- **The cap.** When requests are enabled and a round would be due at `review.max_rounds`
  rounds, Axle stops and
  never auto-completes the task (with or without a write token): the owner decides. With
  `AXL_GITHUB_MERGE_TOKEN` it also posts one comment on the PR, "Review cap reached (5 of 5
  rounds): Axle stops requesting reviews; the owner decides." The re-check ceiling (above)
  stops it the same way.
- **Findings.** A review comment that starts a thread and carries a severity badge
  (`![P1 Badge](…)`, P0 to P3) is a finding, kept with its severity, title, file and line.
  It stays open until someone other than its author replies in its thread (answered) or
  GitHub no longer places it on a line of the diff (outdated). A finding whose thread is gone
  from a complete read of the PR's threads (the comment was deleted) is outdated too; one
  missing from a partial read is never settled for that. The task
  page lists the open findings as **Blocking**
  (at or above `review.blocking_severity`; P0 always blocks) and **Not blocking**.
- **Re-raised.** An unresolved review thread is re-raised when a resolved thread its first
  comment's author opened earlier, with the same finding title (its first line, badge and
  markup left out), sits on the same file, diff side and line, neither thread is outdated,
  and Axle recorded the earlier thread as resolved before the new one was opened. GitHub
  marks a thread outdated once the lines under it change, so the lines are unchanged since
  that finding was raised. GitHub gives no time a thread was resolved: when the engine
  posts a review request, it writes an engine mark naming the round, the head and the
  threads resolved (and not outdated) in the read it decided on, and a mark from between
  the two threads that names the earlier one is the proof. A request comment is not: anyone
  can copy one, and a request alone does not show the earlier thread was resolved (it may
  have been outdated then and current again since). A request posted before Axle kept these
  marks proves nothing either. A re-raised thread does not block on its own: auto-complete
  and auto-merge count it as settled, and it does not send a delivering task back to
  `claimed`. It is still listed, marked "re-raised": in the findings note to the agent, in
  the "not clean" reason ("1 unresolved review thread(s) (and 1 re-raised)"), and on the
  task page, under **Not blocking** whatever its severity. The findings note tells the agent
  to reply why and resolve it. A re-raised thread still holds the next review request until
  it is resolved, as every open thread does. Anything else blocks as usual: another finding
  on the same line, the same one worded differently, or no record of Axle's that the
  earlier thread was resolved in between (a request you posted yourself, even a copy of
  Axle's, records nothing).
  Axle reads only a thread's end line, so a multi-line thread matches on its last line.
- The server creates no subtasks for findings below the cutoff: filing them as follow-up
  subtasks is the agents' rule.

### Auto-merge

With `delivery.auto_merge` (per project) Axle merges a pull request by itself once every gate
passes. It is off by default.

**Turning it on.** Set it to `shadow` first. The `auto_merge` rule then records, on the
Engine page, what it would merge ("shadow: would merge #9, #10 (up to #10)") or why not, and
sends nothing. Once those decisions look right, set it to `on`. `delivery.auto_merge_paused`
(your defaults) stops it in every project at once.

**The gates**, checked on every pass for each PR, the first failing one being the reason:
`delivery.auto_merge` is not off and nothing pauses it; the task is `delivering` with no open
subtasks; the PR is open, not a draft, at the head Axle's row shows and not removed from the
merge queue at that head (for any reason GitHub gives); the configured reviewer (`review.reviewer_login`) has a clean round
on that head, or one [carried](#review-rounds-and-findings) to it by a rebase-only push (the
same patch), or (under `review.source` `local` or `either`) a clean local review receipt on
that head, and the PR is otherwise
clean (no unresolved threads, whatever head they were raised on: a clean round on a newer
head does not settle an older thread; no change request, no unanswered request); CI is green; no
"main is red" hold and main is not red; every changed path is low risk under
`delivery.auto_merge_tiers` with the presets it names merged in (a renamed file counts with both paths, an incomplete file list is
high risk); it is not a release PR (`release-plz-*`) unless
`delivery.auto_merge_release_prs`; and GitHub's merge state is clean, or blocked only because
the base has a merge queue. While GitHub has not computed the merge state yet (`unknown`), the
PR waits with "GitHub is still computing whether PR #N can merge". A high-risk PR stops at gate 6 until you approve its current
head on the task page. That approval is scoped to its changed files and declared task paths;
a follow-up push within `delivery.approval_max_growth` (or the 20-line floor) keeps it, while
an out-of-scope or larger change asks for approval again. You can withdraw an approval there
at any time. Approval is an owner-only UI action and is never available to agent tokens.

**After the queue removes a PR.** A PR GitHub took out of the merge queue (failing checks, or
a conflict with its base) is not queued again at that head. Fix it and push: once the new head
passes the gates, auto-merge queues it again. A rebase that changes no file's patch carries
the clean review over, so no new round is asked for, and the decision and the audit say "clean
Codex review carried from `<old head>` (rebase only)". A push that changes the patch waits for
a new clean round. A high-risk PR still needs your approval (gate 6, as above).

**Stacks.** The bottom PR (the one targeting the default branch) decides for its stack: the
run is the bottom and each stacked PR above it, in order, while each clears its own gates.
When the run is one GitHub-registered stack, one request on its top PR merges it up to there.
Otherwise Axle merges the bottom PR alone; the next one is merged on a later pass, once it has
been retargeted and is the bottom (its head and review are unchanged, so no new review round
is needed). GitHub merges every PR of a stack below the one a request names, so a PR whose
GitHub stack still holds a PR below it that is not merged waits until that one is.

**How it merges.** Like Merge PR: with the merge credential (`delivery.write_credential`),
after reading every head from GitHub again (a moved head sends nothing; the next pass decides
on the new head) and the top PR's GitHub stack (a request that would also merge a PR outside
the decided run, the stack having changed, waits), with the head pinned in the request, through GitHub's async merge route.
Never as an admin. Each run of heads is requested once; a refusal that can clear without a
push (GitHub not reading the PR as ready yet, a draft), or a GitHub that could not be
reached, is tried again with the engine's backoff (doubling up to an hour) for as long as the
gates still pass, without a cap on attempts; a retry that finds the merge done records it.

**Queue admission attempts.** Set `delivery.merge_queue_attempts` per project from 1 to 20.
The default of 3 includes the first enqueue. Auto-merge retries temporary or unexplained
refusals with backoff while the same PR or stack stays eligible. Other readiness checks
neither count as admissions nor reset the count. Set the limit to 1 to see the first refusal.
An explicit permission, branch rule or queue configuration refusal needs attention immediately.

At the limit or on a definitive refusal, the Engine page shows the next attempt time.
One **Ready to merge** card in Needs you shows the failure and offers **Merge** when enabled
(see [Merging a ready stack](#merging-a-ready-stack)). Axle includes a shortened, sanitized
GitHub reason when available. After 30 minutes, auto-merge checks eligibility again and
starts a new count. A push gets a fresh decision at once.

After an upgrade, a previously skipped automatic enqueue refusal or exhausted pending
enqueue can resume when the same PR or stack is eligible again. Axle checks the recorded
failure and current heads before sending. Manual merge requests stay closed.

**Merge queues.** A merge queue takes no custom merge parameters: GitHub fails an async
request that carries `sha` or `merge_method` with "Custom merge params are not supported when
merging via a merge queue". So a PR GitHub reads as `blocked` whose base branch has a merge
queue is added to the queue through GraphQL (`enqueuePullRequest` with `expectedHeadOid`, so a
push in between is still refused), and an async request GitHub fails with that message (a
`clean` PR whose base turned out to have a queue) is followed by that enqueue, once. The
audit then records the method as `queue` ("with the merge queue's method"); the queue merges
with its own configured method.

**A request GitHub is still processing.** The async route answers with a request UUID, which
Axle keeps on the request. A retry reads that request's result first and sends nothing new
while it is pending: merged or enqueued is recorded as usual; `failed` is final at those heads,
with GitHub's message on the Engine page ("GitHub could not merge PR #437: …"). After 10 reads
still pending (some hours, with the backoff) auto-merge stops waiting on it; should GitHub
still finish it, the observer records the audit. The observer records a merge at the
requested head as the request's, but a queue entry only when GitHub made it within two
minutes after the request (as the pause's dequeue reads it, below), or, while GitHub still held
the request (its UUID kept), once that request's result says it queued the PR. A held
request whose result failed or expired is closed without claiming the entry. A late entry
recorded that way is still not one the pause takes out (below): nothing ties that entry to
the request, since someone may have queued the PR again after a removal. Any other entry,
or one whose queue time GitHub did not give, may be someone else's and is not recorded as
auto-merge's. A result GitHub no longer has (it keeps them for 24 hours) is no answer: the
PR is read again and a new request may go.

**What it records.** A comment on each merged PR (tagged `<!-- axl:auto-merge -->`), a note
in the task's thread listing the heads, CI, the review rounds relied on, the risk verdict
with the globs that matched and the stack range, and an `auto_merged` or `auto_queued`
history event. A refused merge is recorded on the Engine page with its class (`forbidden`
names the credential). While auto-merge is on, a delivering PR that does not clear a later
gate gets a quiet note in its task's thread, once per distinct reason. With
`delivery.pr_labels` live, auto-merge also adds the `auto-merged` label to each PR once GitHub
merged it or put it in the merge queue (not when the request goes: a refused request leaves no
label), so merged PRs show which ones Axle merged; a PR that leaves the merge queue without
merging loses it again, and gets the `dequeued` label (see
[Pull-request labels](#pull-request-labels)). Axle takes a label off only when it carries
Axle's description, "Managed by Axle (delivery engine).": an `auto-merged` label made by hand
before Axle made it stays on until you give it that description
(`gh label edit auto-merged --description "Managed by Axle (delivery engine)."`).

**Out of the queue while threads are open.** While auto-merge is `on` (and nothing pauses
it), a PR that sits in the merge queue with review threads at or above
`review.blocking_severity` unresolved (any head, outdated ones included; a re-raised finding
does not count) is taken back out of the queue with the merge credential, whoever queued it
(a person, GitHub's own stack merge, or auto-merge), and its task's thread gets a note naming
the threads. It happens once per head and set of threads, so a PR you queue again by hand at
the same head stays queued. The dequeue counts as Axle's own: once the threads are resolved,
auto-merge may queue the PR again at that head when every gate passes.

**Pausing one PR.** The task page's **Why this did not auto-merge** panel shows, per PR, the
newest auto-merge decision: the first gate it fails (with the high-risk paths and their
globs), "ready, waiting on #N", "would merge #A, #B" in shadow, or the merge or enqueue it
made. **Pause auto-merge** on a row writes a pause on that PR, whatever its head: auto-merge
stops there, so neither it nor any stacked PR above it is merged, and a PR in the merge queue
is taken out of it (with the merge credential; GitHub's queue is read live, not from a cached
read). So is a PR above it in its GitHub stack that is queued, since its merge would merge the
paused PR too. A merge request auto-merge sent just before the pause, which GitHub queues only
afterwards, is taken back out once Axle reads it queued. **Auto-merge paused · Resume** lifts
it, and re-arms a PR that only Axle's own dequeue took out of the queue; a later removal by
GitHub at the same head (a merge-group CI failure, say) still holds it and is noted. Both
leave a note in the task's thread. `delivery.auto_merge_paused` pauses every project at once.
While it is on (and `delivery.auto_merge` is `on`), a PR that auto-merge's own request put
in the merge queue, and that is still there at the head it queued, is taken back out on the next
pass, once per request, with a quiet note in the task's thread (`dequeue_paused`). A PR
someone else queued stays queued, and so does one queued before auto-merge's request or
more than two minutes after it (after a removal, say), or whose queue time GitHub did
not give. The dequeue counts as Axle's own, so once the pause is
lifted auto-merge may queue the PR again at the same head. A PR auto-merge queued before
this check shipped (its request recorded without the `queued` flag) is not taken out: Axle
cannot tell its enqueue from someone else's, so it stays queued, as it did before; take it
out on GitHub if needed. This clears as those PRs merge.

### The follow-up guard

Auto-merge is only as good as what it merges, so Axle watches what happens after. The
follow-up rate is the linked rate on the [Metrics page](process-metrics.md#delivery-health): merges
reverted or fixed forward within seven days, per 1,000 merges. Only a fix linked to the merge
by its task or its description counts; a shared file alone does not. For each project whose
`delivery.auto_merge` is not `off`, the engine checks the rate over the last 30 days
before each pass of its rules, so a pause it sets holds that pass's merges. When it is above
`delivery.auto_merge_guard_rate` (200 by default, one merge in five) on at least
`delivery.auto_merge_guard_min_merges` merges (20 by default; fewer and it never acts),
`delivery.auto_merge_guard` decides what happens:

- `warn` (the default): a high-importance note in Needs you with the counts. Auto-merge goes
  on merging. It is the default because it changes no merge, and it only speaks for
  projects that already use auto-merge.
- `pause`: the same note, and `delivery.auto_merge_paused` turns on (recorded as set by
  `auto-merge guard`), which stops auto-merge in every project.
- `off`: nothing.

The guard acts once per rise. It remembers which merges in the window had been followed
up when it acted, and acts again only when another one is (or when a project it only
warned is switched to `pause`). So when you turn Pause
auto-merge off in Settings, it does not pause again on the same data, nor because a plain
merge arrived; a new revert or fix-forward while the rate is still too high does pause
again. Once the rate drops to the threshold or under (or the sample below its minimum), or
the guard or auto-merge is switched off, it forgets, and the next rise acts afresh. It never resumes auto-merge on its own. The Engine
page's Health tab shows each watched project's rate, threshold, sample and state, and
whether Pause auto-merge is on. If the guard cannot read what it needs, the engine holds
that whole rule pass rather than let auto-merge run unchecked, and tries again on its next
tick.

### Merging from the task page

With the [`delivery.allow_ui_merge`](web-ui.md#settings) setting on for a project and both
`AXL_GITHUB_TOKEN` and `AXL_GITHUB_MERGE_TOKEN` set ([configuration](configuration.md)), the
task page of an open task with an open GitHub PR shows **Merge PR**. It uses the merge token
([permissions](#the-merge-token)).

A new request requires the PR to be ready based on what the engine last read. It requires CI
`passing`, GitHub's mergeable state `clean` (so not a draft, no conflicts, branch rules met,
not behind), and no open [finding](#review-rounds-and-findings) on that PR at or above
`review.blocking_severity`. A PR marked `blocked` can still be submitted when CI passes and
no review asks for changes. The page says GitHub may still queue or reject the request
under branch rules. If the button is disabled, the page lists the reasons.

For a new merge request, Axle checks the setting, the token, the stored
readiness, then GitHub's own view of the PR (still open, not a draft, `clean` or `blocked`,
and its head still the commit whose CI Axle read). It reads the repository's merge settings
with the merge token and selects the first allowed method (merge commit, then squash, then
rebase). If GitHub omits the settings, Axle uses the same order. Axle tries the next
candidate only if GitHub returns a structured validation error naming `merge_method`.
The request sends the head commit in `sha` and sets
`merge_action: default` to `PUT /pulls/{number}/merge-async`. GitHub decides whether to merge
directly or enqueue according to branch rules. A 202 response, or a 409 naming an existing
async request, is saved against the submitted PR before Axle checks it through
`GET /pulls/{number}/merge-async/{uuid}`. While it is pending, the task thread gets a system
note ("Merge requested from the UI for #12; GitHub is still processing it."), **Merge PR** is
disabled, and the server checks that same request every
10 seconds in the background (on the leader replica), including after a server restart; it
never submits a new one. Turning `delivery.allow_ui_merge` off stops new requests, not the
follow-up of one GitHub accepted. For a 409, Axle stores the
existing request's returned method and expected head SHA; a 202 uses returned options when
present and otherwise retains the values Axle submitted. Axle clears the pending request
when GitHub reports a merge, an enqueue, or a failure. GitHub keeps async merge results for
24 hours. If the result endpoint returns `404` after that window, Axle freshly reads the
original PR, then reads its merge-queue entry if the PR remains open, before clearing the
saved UUID: it records a merge or enqueue already visible at GitHub, and only marks the request
failed when the PR is neither merged nor queued. If a required reconciliation read fails or
GitHub returns an unrecognized PR state, Axle keeps the UUID, and the background check tries again
without submitting another merge request.
On a merge the task history records `merged_from_ui` and the thread gets a note. Axle
refreshes the merged PR immediately, with the engine's next read as a fallback if that refresh fails.
An enqueue records `queued_from_ui` and a failed result records `merge_failed_from_ui`
with GitHub's message. A PR GitHub reads as `blocked` whose base branch has a merge queue is
added to the queue through GraphQL (`enqueuePullRequest` with `expectedHeadOid`) instead of
the async route, since a queue takes no custom merge parameters; an async request GitHub
fails because the queue refused its parameters is followed by that enqueue, once (see
[Auto-merge](#auto-merge)). The page also reports refusals.

| GitHub answers | What the page says |
|---|---|
| head moved (before sending, or GitHub reports a head mismatch) | Wait for the engine to read the new commit, then try again. |
| an async response is missing its request UUID | Axle could not read GitHub's response. Try again shortly. |
| `400` (not mergeable), `405`, or `422` | Open the PR on GitHub to see what it needs. |
| `403` | Give the merge token the permissions in [the merge token](#the-merge-token): **Contents** read and write, and **Workflows** read and write if the PR changes workflow files. |
| conflicts, draft, closed, or an unknown mergeable state | GitHub says the PR is not ready; nothing was merged. |
| async merge result is `failed` | Open the PR on GitHub to see what needs attention. |

GitHub's own error text is not shown.

#### Merge queue state

The delivery engine reads each PR's merge-queue entry (`mergeQueueEntry { state position
enqueuedAt }`) and its latest merge-queue event with every PR read, and keeps two facts on
the PR's snapshot:

- **queued**: the open PR is in its base branch's merge queue, at position N. The board card
  shows `Queued #N` and the task page "Merge queue: Queued #N · awaiting checks" (the state
  in words: waiting, awaiting checks, ready to merge, cannot merge, locked). An entry read
  at an earlier head is not shown: a push takes a PR out of the queue.
- **dequeued**: the open PR is out of the queue and its latest queue event is a removal,
  with GitHub's reason and the head it was removed at. GitHub's removal names only the
  merge-group commit it tested, so the engine also reads the PR's latest removal, force push
  or commit: when that is the removal itself, the PR's current head is the head it was
  removed at; when a push came after it, the removal no longer applies and the PR does not
  count as dequeued.

While a PR is queued the engine sends no review requests (nor the note asking the owner to
request one, nor the cap comment) and no rebase or restack nudges (`conflict_note`, the
retarget command note): the queue is already testing it, and a push would take it out. On a
dequeue, `dequeue_note` tells the task's owner, with GitHub's reason, once per removal (see
[the delivery engine](#the-delivery-engine)). With a write credential, Axle also comments on
the PR itself, once per removal: the head it was removed at (short sha) and when, GitHub's
reason in plain words with its raw code in a code span (for example "someone removed it from
the queue by hand (`MANUAL`)"), and the next step: fix what removed it (the checks, or a
conflict: rebase, never merge the base in) and push; with auto-merge on, Axle queues it
again once the new head passes the gates, otherwise the owner decides. GitHub's removal
event does not say who removed a PR by hand, so the comment does not name them. The comment follows the note; when it fails, the note and wake
still stand and Engine Activity names the failure (`the PR comment failed (<class>)`); a
retried attempt that finds the note already posted posts no comment. For a failed-check removal (`failed_checks` or
`CI_FAILURE`, in any case), Axle also reads the check runs of the merge-group commit the queue
tested (GitHub deletes the `gh-readonly-queue/…` branch, not the commit) and names up to five
failed jobs and the merge-group Actions run of the first, for example "Failed merge-group
jobs: lint, msrv. Merge-group run: https://github.com/…/actions/runs/…". If a check's output
summary includes a failed-test or panic line, Axle includes its first such line. When GitHub reports a stack invalidation and a lower PR in the same task or forge
stack has a recorded failed-check removal, the note and Engine Activity identify that lower
PR as the cause.

Reading merge queues needs the GitHub App's **Merge queues: read** permission (see
[keeping the App in sync](#keeping-the-app-in-sync)). When GitHub refuses those fields (an App that
has not accepted the permission yet, or a server without merge queues), the engine reads the
repository's PRs without them, so everything else keeps working, and tries again an hour
later. Meanwhile the PR keeps the queue state last read (a push still clears it), and no
dequeue is noted. On GitHub Enterprise Server,
whose REST API base is `/api/v3`, Axle uses the
synchronous merge endpoint because the async endpoint is not available in the documented
GHES API. A PR GitHub marks `blocked` is enqueued through GraphQL when its base branch has a
merge queue; a clean PR without a required queue uses the synchronous merge endpoint. If that
endpoint returns a `405` explicitly naming the merge queue, Axle enqueues with
`expectedHeadOid` set to the head it checked. Other failures, including unrelated `404` and
`405` responses, do not trigger enqueueing.

### Merging a ready stack

A Needs you **Ready to merge** card ([web UI](web-ui.md#the-needs-you-page)) and
`POST /v1/operator/tasks/{id}/merge` ([operator API](operator-api.md#merge-a-ready-stack))
merge a stack's ready run on the owner's request. A stack is a chain of open PRs of one
project and repository, the bottom first, each based on the head branch of the one below,
across tasks, holding a delivering task's PR. Its ready run is its PRs from the bottom up
that are ready by the engine's snapshot: the task delivering, open, not a draft, not queued
or removed from the queue at its head, CI passing, GitHub's merge state `clean` or `blocked`,
no unresolved review thread at or above `review.blocking_severity`, main not red. The card
shows only while auto-merge won't take that run itself.

Pressing Merge writes one `owner_merge` engine mark per PR of the run: `{intent, run, scope,
at, via}`, where `intent` is the request's id, `run` the PRs ready when pressed, `scope` the
PR's changes then (as [an owner approval](#auto-merge) holds them) and `via` the device.
Nothing else is stored, and there is no migration. Auto-merge's rule then does the merging:
a PR with a current mark passes gate 1 (auto-merge off, shadow or paused, a pause mark),
gate 6 (risk) and gate 7 (release PR), whatever `delivery.auto_merge` says; every other gate
still applies. The run is bottom first, as auto-merge's: the next PR is merged once GitHub
retargets it and its CI is green, a GitHub-registered stack in one request. A run takes only
the PRs that were ready when pressed; a PR above them that becomes ready later waits for the
next press. The merge request pins the head, as auto-merge's.

The run stops, and the card comes back with the reason, when a push takes a PR beyond its
scope (the approval rule: a changed path outside the files and the task's declared paths, or
growth past `delivery.approval_max_growth`, lapses the mark), when the merge queue removes it
at its head, or when the merge fails for good. A push within the scope keeps merging.
**Cancel** withdraws the marks (`{intent: null}`); a request GitHub already accepted is still
followed.

The audit is the owner's: the PR comment says "merged on the owner's request", the task's
thread note "On your merge request, Axle merged …", and history records `merged_from_ui` or
`queued_from_ui`, by you via the device when pressed from one. The merge action's detail
carries `owner: true`, so the merge's record counts it as a UI merge, not an auto-merge
(`delivery_merges` never reads it as `auto_merged`), and it gets no `auto-merged` label.
Merging needs `delivery.allow_ui_merge` on for the project and a merge credential, as
**Merge PR** does, and the delivery engine running.

### Fallback match by short id

For a task with no PR in a project with stages and the GitHub source on, a PR in the
project's repository whose head branch or title holds the task's short id
(`feat/axl-4deae8e3-rate-limit`, `Rate limit (axl-4deae8e3)`) is linked to it
(`branch_match` or `title_match`). With several such PRs nothing is linked; the task page
says "2 PRs mention axl-4deae8e3 — link one" with a **Link** button on each.

For a task that already has PRs, every open PR whose **head branch** holds its short id is
added to its stack (`branch_match`): a stacked PR its agent forgot to report. A title that
mentions the short id is a reference, not ownership, and never adds to such a task. The
fallback never replaces a reported or human link, and never moves a PR linked to another
task.

### Unlinked-PR triage

With `delivery.triage_unlinked_prs` on (off by default, per project), each open PR among
the repository's 50 most recently updated that is still linked to no task after the
fallback match gets a **Triage PR #N** task in the project: no parent, no owner, no plan
gate, normal priority, routed like any new task (the new-task wake and
`fleet.auto_dispatch`). Its body names the PR's URL, branch and title (quoted, as the
author's data) and asks an agent to link the PR to the task it belongs to with
`task_update { pr }`, or to `task_create` one and link it there, then complete the triage
task.

- Drafts, PRs by bot accounts and release branches (`release-plz-*`) get none.
- Each PR is triaged once, ever (an engine mark, `pr_triage`, decides it).
- At most 3 triage tasks are open per project; the rest wait for later passes.
- Axle cancels a triage task once its PR is linked to a task or closes, renamed or moved
  under a parent or not. A triaged PR no longer among the 50 is read on its own (at most
  one read per open triage task and pass) to see that it closed.

### PR stacks

A task that ships as several PRs (`task_update { pr }` once per PR, or the branch match
above) is followed PR by PR: each open PR's state, CI, reviews, findings, files and
conflicts are read and woken on as for a single PR, and every note names the PR with its
place ("PR #109 (5 of 5)"). The task moves to `delivering` only when every open PR is clean
and green ([auto-complete](#auto-complete)); a finding on any of them sends a `delivering`
task back; Merged, Released and Deployed follow the last PR to merge. A closed, unmerged PR
(superseded) is ignored, unless every PR of the task is closed: then the task is
[stuck](#stuck-delivery). **Merge PR** merges the bottom open PR of the stack, and only that
PR's own findings hold it.

### Health

When GitHub fails, the engine backs off instead of retrying hard, and a warn banner under the
top bar says why:

| Failure | What happens | Banner |
|---|---|---|
| No credential | The engine is off | GitHub token missing — delivery stages are paused. |
| `401`, or a credential that cannot be used | That credential waits; retried with backoff | GitHub token rejected since 10:02 — … |
| Rate limit, secondary limit, or the engine's own budget share (`delivery.github_budget_percent`, default 60 % of each window; `budget_capped`) | That credential waits until GitHub's reset (a share raised in Settings applies from the next request; work it already capped resumes at the reset) | GitHub rate limited until 10:40 — … |
| `5xx`, unreachable | Backoff, doubling | GitHub unreachable since 10:02 — … |
| `404` or a missing permission for one repository | That repository waits; the others go on | GitHub: no access to acme/web-app — its delivery stages are paused. |
| An App installation or stored token fails (suspended, rejected, cannot mint or open) | Only the repositories that credential serves wait; the others go on | The project shows `GitHub token rejected`; the log names the credential once |

The banner clears on the next good read. Nothing is lost while paused: the next good read
reads the current state. Cards of affected projects show `stalled · GitHub token rejected`
(or the failure in the same words), and the Projects page's Delivery panel has a health line
("GitHub: ok, checked 40s ago") and the token's expiry, if GitHub reports one (highlighted
within 7 days). With several read credentials in use (the App for some repositories, a token
for others), it shows the one that expires soonest among those that answered in the last day,
and names it: "GitHub token (stored read
token …abcd) expires 2027-01-10". **Recheck now** on the task page asks the engine to read the task's
repository at once.

Only the leader runs the engine, never a `web` pod (with the chart's `worker.enabled`, the UI
is served by web pods). Each reconcile pass stores its time and the server that ran it (host
and `AXL_ROLE`), so the Engine page's Health tab gives the same answer on every server, web or
worker: `Running on axl-worker-0 (worker), last pass 2m ago` while the last pass is within 3 ×
`AXL_ENGINE_RECONCILE_SECS`, `No engine pass since … (expected every …s)` with a **stale**
chip when it is older, and `No engine pass recorded yet` before the first
([Health tab](web-ui.md)).

### The delivery engine

How to turn it on, its guarantees and how to operate it: [Delivery engine](engine.md).

The engine is the one system that tracks delivery. After each read it runs its rules for
every in-flight PR it has a snapshot of, whatever the task's status, and for 30 minutes more
for a task that just left the in-flight set (done, or at its last stage):

| Rule | Acts when | Does |
|---|---|---|
| `ci_note` | CI is failing on the head | notes the failing checks in the task's thread and wakes the owner; holds the note while every failing check also fails on the default branch ("main is red"), then nudges once when main is green |
| `blocked_clean_note` | the task is blocked and its open PR is clean | notes it in the task's thread and wakes the owner to review whether the wait still applies |
| `findings_note` | review threads not opened by the PR's author are unresolved, or someone asked for changes | notes the open feedback and wakes the owner (the owner's own replies change nothing, so they post no note) |
| `review_round` | Codex has a round and the head is unreviewed with no review carried forward from its newest round, every thread is settled and no request is pending (a request lapses after 30 minutes); this includes a changed head after a clean round. A same-head review or same-patch rebase/restack needs no new round. Or Codex has no round yet and replied without reviewing, or posted nothing within `review.first_round_wait` | comments `review.request_message` with Axle's attribution line (with a write credential, or your token under `review.request_as = pat`), or tells the owner to (without one); at `review.max_rounds`, the cap note |
| `stack_retarget` | the PR's stacked parent merged (a chain of merged parents is followed to the first branch still open) | retargets the PR (with `delivery.retarget_stacked` and a write credential), or tells the owner the `gh pr edit` command, with restack guidance from the chain's merge methods |
| `conflict_note` | the PR conflicts with its base while the task is `claimed` or `delivering` (once per head) | notes it and wakes the owner; a PR on an open stacked parent is told to restack |
| `dequeue_note` | the open PR was removed from its merge queue while the task is `claimed` or `delivering`, at its current head, within the last 24 hours (once per removal), with no push since | notes it with GitHub's reason (and, for failed checks, the failed jobs and the merge-group run) and wakes the owner (`dequeued`) to fix it and push; auto-merge, or the human owner, queues it again |
| `auto_complete` | `delivery.auto_complete`: (never for a parent with a subtask not `done` or `cancelled`) every open PR of a `claimed` task is clean; or the stack merged into the default branch while the task is `claimed` or `blocked`; or new unresolved threads appear on a `delivering` task before Merged | completes the task, or sends it back to `claimed` (a live task whose delivery already finished is completed by the [released sweep](#auto-complete), which is not a rule) |
| `stage_merged` | the PR merged into the default branch (or through merged stacked parents) and no PR of the stack is open | records Merged |
| `release_stage` | a GitHub release (or tag, per the release source) that is not a draft or prerelease and matches the tag pattern contains the merge commit | records Released with that version (a released task that waits for Deployed is recorded in later versions that contain it too) |
| `deploy_stage` | a successful GitHub deployment to the required environment contains the merge commit (another environment: its exact commit) | records Deployed (another environment: an `environment_deployed` note) |
| `auto_merge` | `delivery.auto_merge` is `shadow` or `on`: a `delivering` task's PR (no open subtasks) is open at the head Axle shows, reviewed clean by the configured reviewer, green, not held by a red main, low risk under `delivery.auto_merge_tiers`, not a release PR (unless `delivery.auto_merge_release_prs`), and clean on GitHub (or blocked only by a merge queue); `delivery.auto_merge_paused` or a pause on the PR stops it | `shadow`: records "would merge #A, #B" and sends nothing. `on`: merges the bottom PR's cleared run (see [Auto-merge](#auto-merge)), and notes once per reason why a delivering PR waits; takes a queued PR with unresolved blocking review threads out of the queue, and, while `delivery.auto_merge_paused` is on, a PR auto-merge itself queued |
| `stack_register` | `delivery.register_stacks`: the open, non-draft PR targets an open linked PR's branch (or an open unlinked PR's, when no linked PR has that head; the reason then names it: "base is #N (not linked to a task)"), in a chain of open PRs down to the default branch, and GitHub does not show it right above that parent in a stack ([stacked pull requests](#stacked-pull-requests)) | registers the chain as a GitHub stack, adds to the parent's stack, or unstacks a stack that no longer matches (with a write credential), or tells the owner the `gh stack` commands |
| `stack_order` | `delivery.register_stacks`: two or more open PRs target the same open parent PR's branch, which a linear stack cannot hold | creates an "Order stack" task related to the parent PR's task and (unless every other PR is a draft, when the one ready PR goes at the bottom without a question; drafts are never offered) asks the coordinator (the agent holding the parent PR's task, else the owner of the siblings' shared parent task, else you, in Needs you) which PR goes at the bottom with one quick reply per PR ("#N at the bottom"; posting that text in the task's thread works too); then tells each other PR's owner the `git rebase --onto` and `git push --force-with-lease` commands, retargets the PR onto the bottom PR's branch once the push shows (or tells the owner `gh pr edit <n> --base <branch>` without a write credential), asks you after `needs_you.escalate_after_hours` without an answer, and completes the task once the order is stacked (without a write credential, once every other PR targets the bottom PR's branch: registering the stack is then `stack_register`'s own note) (cancels it once the set breaks, including when the parent PR merges or closes; refuses a changed bottom once part of the order is carried out) |

For `release_stage` and `deploy_stage` the engine reads, per repository and pass, one release
(or tag) list, one deployment list (and up to 5 deployment statuses) and at most 10 compares,
and keeps what it learned on the merged PR's snapshot. Releases and deployments fail
separately: when one cannot be read (a token without the Deployments permission, a limit),
the other is still kept and used, and that rule skips with "deployments unreadable:
missing_permission" (or the class that failed) until a read works.

Besides the rules, each read writes what GitHub says to the task's rows, and two notes come
from what changed between reads: the **restack note** when a stacked parent was force-pushed
(its new head does not contain the old one), and **"PR #N now targets X"** when GitHub
retargeted a stacked PR itself after its parent merged.

Every rule records a decision on every run, an action or a skip with its reason, in
`engine_actions` (one row per PR, head, rule, task and decision; a repeat only counts). Each action
is claimed in a send ledger (`engine_sends`) before it is sent and marked sent, skipped or
failed after, so a retry or a restart never sends it twice; a failure is retried after 1, 2, 4
… minutes (at most an hour) and given up after 6 attempts (an auto-merge is not given up while
its gates pass), with its error class (a credential
error keeps its own name, such as `installation_suspended` or `no_write_credential`) on the
Engine page. Writes use the repository's write credential (the GitHub App, a stored merge
token or `AXL_GITHUB_MERGE_TOKEN`). See the decisions on the **Engine** page (`/ui/engine`)
and, per PR, under "What Axle did and why" on the task page.

**An embedder's rules** (`AppState::with_engine_rules`) are recorded only, shown as
**not sent (shadow)** on the Engine page's **Activity** tab, until `delivery.engine_rules` sets them to `engine` (Settings,
per project or in your defaults: `acme.ping=engine`). Built-in rules always run on the engine;
an entry for one is ignored (the Engine page says so).

**Open PRs only:** review requests, the review-cap comment, retargets and the CI, findings,
conflict and review-wanted notes are about an open PR. The engine never decides one for a
merged or closed PR, and just before sending one it reads the PR's newest snapshot and Axle's
PR row again: if either shows the PR merged or closed, it records a skip ("not sent: the PR
is merged now") and sends nothing. Completing the task on merge and the Merged, Released and
Deployed stages still act on a merged PR.

**Upgrading from a server with the old GitHub poller (before 0.2.0).** Merge the release only
after the deployed 0.1.16 server's **Shadow** tab (removed since) shows no unexplained difference for any
rule. At its first start the new server backfills what the old poller did (its review marks,
and every note, request, completion or stage it made for the same decision), so it never asks
for a review or posts a note again. `AXL_ENGINE_SHADOW`, `AXL_ENGINE_RULES_FORCE_POLLER` and
`AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` are no longer read (set, startup names them in a warning);
the `axl_github_cycle_*` metrics are gone and the `github_poller` tick loop is now
`delivery_engine`. The one thing the old poller recorded that the engine does not is the
"skipped wake" log entry for an owner's own review replies (neither ever posted a note or woke
anyone for them). An embedder that drove `Poller::cycle_once(cap)` per scope calls
`Engine::tick_once` instead.

## Stacked pull requests

Axle recognizes a stack when an open PR targets the head branch of another open PR linked to
a live task in the same repository. It records cross-task parents on the child PR and clears
that relation when an open child's base changes; a child merged into its parent's branch keeps
it, and follows the parent to Merged (see [What it does](#what-it-does)). PRs within one task are ordered by their base branches.

**What agents do.** To stack on another task's work, start your branch from its branch and
open your PR with that branch as the base. Axle registers the GitHub stack itself (see
[GitHub stacks](#github-stacks)), so agents do not run `gh stack init` or `gh stack submit`;
without a write credential the task thread gets the commands; when the setting is off or a
PR in the chain is a draft or shares a base with another, run `gh stack init --base <trunk>
<branches…> && gh stack submit` yourself. The `axl guard` warning says this when your paths overlap a task that has a branch; the
`overlap_note` on `task_claim` and `task_update` says it only when the overlap is the same
code (`severity` `same_region`), and says to work in parallel when only the paths overlap.

When a stacked PR conflicts, its task thread gives restack commands
(`gh stack checkout <PR URL> && gh stack rebase --upstack && git push --force-with-lease
origin <branch>`, or `git rebase --onto` as the fallback) and tells the agent to keep the
branch based on its open parent. The checkout pulls the stack Axle registered on GitHub into
local tracking. Every restack command starts at the notified agent's own branch and pushes
only the branches it names: `--upstack` rebases from the checked-out branch to the top, so
the parent below is never rewritten, and the note never uses `gh stack push`, which pushes
every branch in the stack, the parent's included. A branch above the notified one that `--upstack`
also moved in that clone is left unpushed: it belongs to its own task, whose owner gets a
restack note once the pushed branch moves. Branch names in these commands are shell-quoted
when they hold characters a shell would interpret. If a parent is force-pushed, Axle compares
the old and new heads; a rewrite sends one restack note and wake per PR stacked directly on
that parent, to that PR's task, once for that new head. Its command rebases only that
child's branch (`git switch <branch> && git merge --ff-only origin/<branch> && git rebase
--onto origin/<parent> <old-parent-tip>`) and pushes only it, never the parent's; it does not use `gh stack rebase --upstack`, so a
conflict in a branch above cannot stop the push. It fetches the old parent tip by its id when
the clone lacks it, and if the parent is force-pushed again before the child moves, the next
note still rebases from the tip the child is actually based on, even after the child gained
commits of its own. A child that already contains the new parent head needs no note. A child
whose branch holds none of the parent's earlier heads (rebased elsewhere) gets a note with no
command, asking for a manual rebase, since a rebase from a tip it never contained would replay
unrelated commits. A PR stacked higher up is told once the PR
below it is pushed again (that push is a rewrite too), so the stack restacks bottom up and no
owner force-pushes a branch that belongs to another task. The exception is a child whose task
nobody holds: nobody would push it, so one PR stacked on it is told instead (the
lowest-numbered one whose task, or a task stacked above it, has an owner), with a command that
restacks and pushes the ownerless branch first, then its own (any other PR on that branch is
told once it moves; that push is not news to the PR that carried it, so it gets no second
note for it). An ownerless child with nothing stacked on it keeps
its note in its own thread, for whoever claims the task.

#### Auto-restack

With [`delivery.auto_restack`](web-ui.md#settings) set to `on`, Axle restacks a child
itself when its parent is force-pushed, instead of only sending the note, but only when the
result is certain:

1. The child's branch must be in the parent's repository (GitHub says it is not a fork's)
   and still at the head Axle last saw. A push Axle has not seen yet is never overwritten.
2. The child's own commits (those since the parent's old head; at most 20, none a merge
   commit) must touch no path the parent's rewrite changed between its old and new head (a
   directory and a file inside it count as the same path). Then the commits apply without
   any merge, so there is no conflict to resolve.
3. Axle rebuilds each commit with GitHub's Git Data API (one tree and one commit per commit,
   keeping its message and author; the committer is the write credential and signatures are
   not kept) and moves the branch with GraphQL `updateRefs`, leased on the exact old head
   (`beforeOid`): if the branch moved in the meantime, GitHub refuses and nothing changes.
   Before the branch moves, the Engine page records the head it is about to push, so if Axle
   stops after the push it still tells the owner once it sees the child at that head. A push
   that gets no clear answer from GitHub sends no note until a later pass can tell whether
   it landed; after 3 such answers Axle sends the note.
4. The child's task gets **Restacked #N onto #P's new head**, asking its owner to update
   their clone (`git pull --rebase`) before they push again. The push is a rewrite of the
   child, so PRs stacked on it are handled the same way in turn.

Anything else (an overlapping path, a merge commit, more than 20 commits, a tree too large
to read whole, a refused lease, any error, or a check that takes over a minute) falls back
to the restack note above. Axle never resolves a conflict. A child that carries ownerless
branches below it always gets the note.

Axle restacks without a clone, because the container image has no `git`: it needs only the
write credential (the GitHub App with Contents: write, or a merge token), and uses no disk.
In `shadow` (the default) Axle makes the same reads and records on the Engine page, rule
`auto_restack`, what it would do (`would restack #N…` or why not), pushing nothing; `off`
skips the check. Decisions in `on` are recorded there too.

After a parent merges, GitHub may already have changed an open child's base. If it has not,
Axle retargets the child to the parent's base using `AXL_GITHUB_MERGE_TOKEN` when
[`delivery.retarget_stacked`](web-ui.md#settings) is on. Otherwise the child thread gives the
exact `gh pr edit <number> --base <branch>` command. A merge commit preserves the parent's
commits, so no rebase is needed; after a squash or rebase merge, restack onto the parent's base
with `gh stack checkout <PR URL> && gh stack rebase --upstack && git push --force-with-lease
origin <branch>` or `git rebase --onto`.

### GitHub stacks

With [`delivery.register_stacks`](web-ui.md#settings) on (the default), the engine registers a
chain of open PRs as a GitHub stack, so GitHub shows it as one. A chain is an open, non-draft
PR whose base is the head branch of an open linked PR, and so on down to the default branch.
When no linked PR has that head branch (or only a merged or closed one the child does not
record as its parent, on a reused branch), the open PR whose head it is counts as the parent
even though no task links it (a repository pass stores every open PR it reads, linked or not),
when its head branch is in the repository itself: a fork's branch of the same name (a fork
PR from its own `main`) is never a parent, and neither is a PR whose stored snapshot does
not say yet (read before Axle recorded it) until it is read again.
Its snapshot must still be current. One the newest complete repository read (one that
succeeded and listed every open PR from the top, not cut at the page cap or resumed from
where an earlier pass stopped) did not list has left the open list, and is no parent. One
the newest repository read of any kind did not refresh (a repository with more open PRs
than one pass reads, or a failed read) is read again on its own, once a pass, and taken only
if it is still open (its stack membership then counts as not read until a repository
pass reads the stacks again, and it is read again on the next pass until a repository read
lists it); when that read fails (a capped budget, a limit) it is not
taken, and the reasons say why ("#N on `branch` (not linked to a task) not taken: …").
Other open PRs on such a parent's branch count as siblings whether a task links them or not, forks
included
(one that cannot be read again still counts). Siblings that include a PR no task links get
no ordering round, since no pass would tell that PR to move: `stack_register` skips with
"… not linked to a task, so Axle does not order them; the owner decides". The chain goes on below it, and the `stack_register`
and `stack_retarget` reasons end with "base is #N (not linked to a task)". A sibling order under such a parent is filed
under the child PR's task, since the parent has none.
The engine reads which stack each PR is in once per pass and acts only on what it has read:

- **Nothing of the chain is stacked:** it creates a stack, bottom to top.
- **The parent is the top of a stack:** it adds the PR (and any parents above that top).
- **The PR is in a stack right above its parent:** nothing to do.
- **The PR is in a stack, but not right above its parent** (it was retargeted, or sits in
  another stack): it unstacks that stack first; a later pass adds or creates.
- **Two or more open PRs on the same branch anywhere in the chain** (siblings) cannot share a
  linear stack: the PR is skipped until their order is decided
  ([sibling order](#sibling-order)).
- **A draft PR in the chain** is not registered: the PR is skipped until its parents are
  ready for review.

Right before each write it reads the stacks again and sends nothing if GitHub already shows
the change. The writes use the write credential, which needs **Pull requests: write**; if
GitHub refuses (403), the task thread names that permission once. Without a write credential
the task thread gives the `gh stack init --base <trunk> <branches…> && gh stack submit`
command instead. For an unowned task created by a human, Axle also sends that command to the
human coordinator in a separate **Needs you** message: a task-thread note alone does not reach
the human. Owned tasks and tasks created by an agent keep the existing task-thread routing to
their owner or creator. The two notices are deduplicated separately. A merged parent stays in
its stack: after GitHub (or `stack_retarget`) moves the child onto the default branch, the
engine leaves the stack alone.

#### Sibling order

When two or more open PRs target the same parent PR's branch, the `stack_order` rule asks who
goes at the bottom, once per set:

1. **Who decides (the coordinator):** the agent holding the parent PR's task; else the owner
   of the parent task the siblings share; else you.
2. **The question:** a task "Order stack: #6 and #7 on feat/5", related to the parent PR's
   task (not its subtask, so finishing it never moves that task to review), open only to the
   coordinator's host and harness. Its body lists each PR's changed files
   and their overlap, CI and review state, and a recommendation (the clean one at the bottom,
   else the lowest number). Its thread carries one quick reply per sibling ("#6 at the
   bottom"; the first four as buttons). Without an agent coordinator it shows in Needs you.
3. **The answer:** the newest post in that thread naming exactly one sibling as
   `#N at the bottom`: a quick-reply click, or the coordinator posting it with `task_post`.
   The engine's own posts (the facts and the recommendation) never count. Once part of the
   order is carried out (a PR already targets the lower PR's branch), a newer answer naming
   another bottom is refused: reversing in place would make the branches depend on each other
   in a loop. The coordinator gets a note "PR #N stays at the bottom" with the
   `gh pr edit <n> --base <parent>` and `git rebase --onto` commands that move the PRs back;
   after that, posting the new answer again applies it.
4. **The rebase:** each other PR's task owner (the coordinator when that task has none) is
   told to run `git fetch origin && git rebase --onto origin/<lower> origin/<parent> <upper>`
   and `git push --force-with-lease`, once per decision and lower-PR head: a push to the
   lower PR before the upper one shows the rebase asks again. When that task has no owner
   and the coordinator is the human, or an agent that did not create it, the coordinator
   gets the commands addressed to it in the ordering task's thread (the human in Needs
   you), naming the upper PR's task.
5. **The retarget:** once that PR's head contains the lower PR's head, the engine moves its
   base to the lower PR's branch (the write credential; without one, the owner gets the
   `gh pr edit <n> --base <branch>` command, and with no owner the coordinator gets it the
   same way as the rebase commands, once). The proof is the PR's commit list; GitHub lists
   only its last 30, so for a longer PR the engine asks GitHub's compare API once per pair of
   heads. A shared older commit is no proof. The chain is then linear and the next pass
   registers the stack.
6. **Done:** the ordering task completes itself once every other PR targets the lower branch (with
   one, once GitHub shows it in a stack right above the lower PR; without a write
   credential it does not wait for the stack: registering it is then `stack_register`'s
   own `gh stack` note, outside the ordering round). It is cancelled if the
   parent or a sibling merges or closes first. When the parent PR merges or closes, GitHub
   retargets the siblings onto its base, so the engine finds the round through a mark each
   sibling carries, from any pass of the parent or a sibling, merged or closed ones included:
   it completes the task if every other PR already targets the lower branch, else cancels
   it. The same happens while the parent stays open once fewer than two siblings are still
   on its branch (or on such a sibling's branch, as the order says) and no open sibling's
   pass leads back to the round, for example one sibling closed and the other retargeted
   by hand. A set that forms again after the engine closed
   its ordering task is asked anew; one you closed yourself is not asked again. A PR that
   joins (or a sibling that leaves) while a round is open (its task not done or cancelled) waits for that round to close, so
   two ordering tasks never pick competing bottoms; the changed set is asked next. Since
   the newcomer still shares the parent's branch with the lower PR, the stack cannot be
   registered yet, so the open round completes as soon as its upper PRs target the lower
   branch, without waiting for GitHub to show the stack.
7. **No answer** within [`needs_you.escalate_after_hours`](configuration.md) of an agent being
   asked: the question goes to you too, once.

Three siblings take two rounds: once the two upper PRs sit on the bottom one's branch, they
are siblings there and a new question follows. `delivery.register_stacks` off turns the rule
off.

**Drafts.** A draft cannot merge first, so it goes above every ready (non-draft) sibling:

- **Exactly one ready sibling:** nothing is asked. Axle still creates the "Order stack" task
  and posts its decision in the thread as the answer, "#7 at the bottom (decided by Axle: the
  others are drafts)", then carries the order out as above: each draft's owner gets the
  rebase commands and the draft is retargeted onto the ready PR's branch. With a draft above
  the bottom, the round completes once it is retargeted: a draft is not stacked, and
  `stack_register` stacks it once it is marked ready. To pick another bottom, post
  `#N at the bottom` in the thread (refused, as above, once part of the order is carried out).
- **Two or more ready siblings:** the question offers only the ready ones as quick replies,
  and the recommendation is among them. The drafts move onto the chosen bottom with the
  other upper PRs; two or more drafts there are ordered by the next round.
- **Every sibling a draft:** nothing is asked until one is marked ready.

A draft's own pass is skipped ("PR is a draft") until a round that holds it is open; then it
gets its rebase and retarget like any other upper PR. A draft marked ready mid-round stays an
upper PR of the order already decided.

## Released and Deployed from GitHub

For a `github.com` project with stages that reach Released or Deployed, the engine reads
GitHub's releases, tags and deployments, but only while a merged task waits for that stage
(releases also while a released task waits for Deployed, so a newer release records it in its
version): a repository with nothing waiting costs no request for them. It needs the
**Contents** and **Deployments** read permissions ([the token](#the-token)) and GitHub PR
reads on for the project (the merge commit comes from them). A stacked PR that followed its
parent into the default branch is matched by the commit its task's Merged stage recorded (the
parent's squash or rebase commit), not by its own merge into the parent's branch.

### Releases or tags

- **GitHub releases** (the default): the newest releases. Drafts and prereleases never count;
  a draft counts once it is published.
- **GitHub tags**: the tags GitHub lists, for repositories that tag without making releases.
- **Tag prefix**: with `v*`, only tags starting with `v` count; with `web-v*`, only `web-v…`.
  The `*` may only come last, and a prefix without `*` matches that one tag. Use it in a
  **monorepo** where several projects share one repository: give `web` the prefix `web-v*`
  and `api` the prefix `api-v*`, and a `web-v2.0.0` release never moves an `api` task.
- Only releases published after the task merged count, so turning the source on does not
  replay the repository's history.

The oldest eligible release that **contains** a task's merge commit moves it to Released:
the engine applies it as a `released` signal with source `github` and delivery id
`github:<release id>:<task short id>`, which records the version with the task (a later deploy
of that version moves it) and logs the signal once per task. A task the release does not
contain stays at Merged for the next one. A task already at Released that still waits for
Deployed is recorded in every later eligible release that contains it (it does not move),
whatever released it first (an older release, a generic report) and whatever was released in
between (a hotfix from an older line). So a deploy report that names only the newest version
moves every task that version contains.

**A task with PRs in several repositories** (a PR linked from another project's repository)
moves to Released, or Deployed, only once **every** one of its merged PRs, including its other
PRs in the same repository, is in an eligible release (or a successful deployment to the
required environment) of its own repository, each compared with that PR's own landing commit.
Until then the engine's decision names the PR it waits for ("acme/api#9 is not in a release
yet"). Only the engine's own evidence moves such a task: a
[generic signal](#released-and-deployed-generic-signals) cannot say which repository it
shipped, so it leaves the task (see below).

### What "contains" means

A release contains a merge commit when GitHub's compare of the two
(`compare/{merge}...{release}`) says `ahead` or `identical`; `behind` or `diverged` (a
hotfix release cut from an old tag, say) do not. An answer is kept on the merged PR's
snapshot and reused while its merge commit stays the same.

### Deployments

**GitHub deployments** reads the newest deployments with their latest status. One counts once
that status is `success`; `queued`, `pending` and `in_progress` write nothing, and `failure`,
`error` and `inactive` never count.

- To the project's **required environment** (default `production`, any letter case), a
  deployment created after the task merged whose commit contains the merge commit (same test
  as releases) moves the task to **Deployed**. A task not yet released gets Released as
  implied. At the last stage the task is done.
- To another environment, a deployment of the task's exact merge commit is noted on the task
  (`deployed staging` on the card); nothing moves, and no compare is spent on it.

### Rate-limit cost

Per repository and pass, while something waits: one release (or tag) list, one deployment
list, and at most 10 compares, oldest candidate first, skipping those already answered. A
read that fails (a missing **Contents** permission, a limit) is logged and never holds back
the PR reads.

## History

Delivery adds these [history](mcp-tools.md#task_get) kinds, also sent as the `kind` of
`TaskChanged` events ([HTTP API](http-api.md)): `pr_linked`, `pr_relinked` (written before PR
stacks, when a new PR replaced the old one; the previous PR is recorded), `pr_unlinked` (the
removed PR is recorded), `ci_changed`, `stage_reached` and `delivered`.
History is append-only. `ci_changed` is recorded when the CI word of the PR's head changes
(payload `state`, `head_sha`, `failing`); without the GitHub source `delivery.pr.ci` stays
`none`. The live `TaskChanged` event also uses `ci_changed` when GitHub reports another PR
change (title, state, mergeability, reviews), so the board and task page refresh.

A [generic signal](#released-and-deployed-generic-signals) to another environment than the
required one adds `environment_deployed` (payload `environment`, `version`, `url`) to each
task it names; it never moves a stage. A Released or Deployed stage reached by a signal keeps
the signal's `version`, `environment` and `url` on its timeline row.

Releases and deployments read from GitHub come in a later release.

## Pull-request labels

For every linked task PR, the delivery engine plans an `axle` label, a conventional type
label, risk tier, the task owner's harness, and `stacked` when the PR targets another PR.
It also marks breaking changes, security-sensitive changes, release PRs, reverts, and
dependency updates when their title, commits, or changed paths identify them. `auto-merged`
marks a PR that auto-merge merged or put in the merge queue (added as it acts, and taken off
if the PR leaves the queue without merging). `dequeued` marks a PR that left the merge queue
without merging, whoever removed it; it is a history marker and stays, even if the PR is
queued again or merges later. Type comes
from the PR title first and then from commit messages. The project may rename the built-in
labels in `delivery.pr_labels`.

`delivery.pr_labels` defaults to `{"mode":"shadow","names":{}}`: the Engine page records
the labels Axle would apply, without changing GitHub. Set its mode to `live` to reconcile
labels on linked PRs after a push. Live mode creates missing labels with an Axle ownership
marker, adds the desired labels, and removes only labels that Axle created. A same-name
manual label is left untouched. Live mode requires the GitHub App's **Issues: write**
permission; GitHub may ask an installation administrator to approve the permission change.
The Engine page reports a rejected label write with the missing permission.
After changing the App permission and approving the installation update, push a new commit to
the PR to retry a refused write. Axle checks and reconciles labels on each new PR head, so the
next push also repairs external changes to Axle-managed labels even when the desired label set
is unchanged. Repeated observations of the same head and label set are idempotent. If GitHub's
labels already match, Axle retains a skipped reconciliation in its internal action audit, but
does not show it as Engine Activity because no label write occurred. The Activity row appears
for completed label changes, and failed writes remain visible for diagnosis.

## Verification checklist

With `delivery.pr_checklist` on (the default), the delivery engine keeps a short checklist in
the body of every open PR linked to a task, from facts at the PR's current head:

- **Specs:** "Specs: N of M pass at `<sha7>`", from the task's latest `axl check` at the head
  (only when the task has approved specs). An `expect = "fail"` spec that fails counts as
  passing, as it does for `task_complete`. A step task with no approved specs of its own
  shows its direct parent's instead, as "Specs (axl-<parent>): N of M pass at `<sha7>`",
  counting only the step check's reports that name the parent's spec file.
- **Guardrails:** whether that `axl check` passed.
- **Local review:** the reviewer and outcome, from a local review receipt at the head, else
  from the review the check recorded; unticked when none is recorded.
- **CI:** the rollup at the head. Once green, the tick holds while CI is pending again at the
  same head, so editing the body (which may re-run CI) never loops; a failure or a new head
  unticks it.
- **Review threads:** all resolved; unticked as "not fully read" while GitHub's thread
  listing is incomplete (a paging error or the page cap).

The head's short sha is in each head-tied line, so a push unticks them until the new head's
facts arrive. Axle rewrites only the text between `<!-- axl:verification:start -->` and
`<!-- axl:verification:end -->`; everything else in the body is kept as written (line ends
normalised to LF). A body without the markers gets the section appended once at the end. If
someone removes it later, Axle records that and never puts it back. A body that would exceed
65,536 characters is not written: the action fails with that reason and is retried
later, so a shortened body gets the checklist.

Each pass compares the render's digest with the one in the rule's `pr_checklist` mark at the
head: an unchanged render makes no GitHub request; a changed one costs two (a GET of the full
body and, when it differs, one PATCH with the write credential). The checklist is cosmetic:
no gate reads it, and merge readiness and auto-merge do not change. To opt out, set
`delivery.pr_checklist = false` for the project (Settings, or the repo config file).

### Extra items

`delivery.pr_checklist_items` adds your own items after Axle's, inside the same section, for
example `[{"id": "qa", "text": "QA signed off", "reset_on_push": true}]`. Each renders
unticked, with an invisible `<!-- axl:item:<id> -->` tag on its line. Tick it on GitHub and
Axle keeps the tick whenever it rewrites the section: it reads the ticks from the body before
each write and records them in its mark, so a tick alone never makes Axle rewrite the body.
A push keeps the tick unless the item has `reset_on_push = true`; then a new head unticks it,
including a tick made after Axle's last write and one made between the push and Axle's next
write (Axle cannot tell those apart from a tick on the old head).
Renaming an item's `text` keeps its tick (the `id` names it); removing the item from the
setting removes its line on the next write. The ids, the 20-item limit and the 120-character
text limit are checked when the setting is saved.

An item with `"check": "extension:<name>"` (a name of at most 64 lowercase letters, digits,
`.`, `_` and `-`) is ticked by that extension instead of by people: Axle drops a tick someone
makes on it, and ticks it only when the extension recorded a tick for it at the PR's current
head. The extension posts the `axle.pr_checklist_item` action to
[`POST /v1/engine/actions`](http-api.md#delivery-engine-v1engine) with `params` `{"item": "<id>", "extension":
"<name>", "ticked": true}` (`ticked` defaults to true; `false` unticks) and the PR's `repo`,
`pr` and `head_sha`. A tick for an item the PR's project does not configure with that
extension's `check` fails (`invalid_params`) and records nothing. Otherwise Axle records it in the `pr_checklist_item:<id>` mark at that head and
rereads the PR, so the next write shows it. A push unticks the item until the extension ticks
it again at the new head, so such an item cannot also set `reset_on_push`. Any caller with
the human role can post a tick under any extension name: the name says which extension the
item waits for, not who may tick it.
