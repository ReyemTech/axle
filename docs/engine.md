# Delivery engine

The delivery engine is the part of `axl serve` that follows your tasks' pull requests on
GitHub after an agent opens them: it reads each PR, keeps the task's delivery state up to
date, and acts on what it sees (a note to the agent, a review request, a completion, a stage
move). Since the old GitHub poller was removed (0.2.0), it is the only thing that does.
This page is for the operator: how it works, how to turn it on, what it guarantees and how
to run it. What delivery means for a task (stages, PR links, auto-complete) is in
[Delivery stages](delivery.md).

- [How it works](#how-it-works)
- [Turn it on](#turn-it-on)
- [The rules](#the-rules)
- [Guarantees](#guarantees)
- [Operate it](#operate-it)
- [Upgrade from a poller-era release](#upgrade-from-a-poller-era-release)
- [Extend it](#extend-it)

## How it works

Four steps, in order: **observe** the forge, store a **snapshot**, **decide**, **act**.

- **Observe.** Something puts a repository or a PR on the work queue (`engine_work`): a
  [webhook](delivery.md#webhooks), the periodic **reconcile**, or a nudge (**Recheck now** on
  the task page, a merge from the task page). The observer claims the item and reads the
  forge, mostly one GraphQL query per page of open PRs
  ([what it reads](delivery.md#what-it-reads)).
  Webhook and manual nudges are queued only for repositories the engine currently tracks.
  Each item carries its **origin** and is claimed by priority, highest first: **manual**
  (Recheck now, a merge or auto-merge change from the UI), **rule** (a read the rules ask for,
  such as a task change or a re-read of an unlinked PR), **webhook** (with the event and
  delivery id), then **reconcile**. A queued item keeps the highest priority asked for; a
  lower one never lowers it. What is queued while an item runs is the run after it (a lease
  that runs out is taken over at the running attempt's priority); a run that fails retries
  at its own priority, or as what was queued meanwhile when that is higher, on that one's
  schedule.
  Unlinking a PR nudges the task's remaining current PR so its delivery state is refreshed.
- **Snapshot.** What it read is stored as one forge-neutral snapshot per PR
  (`pr_snapshots`): state, head, CI, reviews, threads, files and, for merged PRs waiting on
  later stages, releases and deployments.
- **Project.** Right after a snapshot is stored, the **projector** writes what it says to
  Axle's own rows: the PR row's state and `mergeable` word, CI, review state, rounds and
  findings, file reservations, stack parents, the fallback match by short id (and, with
  `delivery.triage_unlinked_prs`, a triage task for each open PR still unlinked), and the
  source's health. It records state; it never decides.
- **Decide and act.** After each drain the rule pass runs every rule on every in-flight PR
  that has a snapshot (and for 30 minutes more on a task that just left the in-flight set).
  An open PR whose snapshot is older than twice the reconcile interval
  (`AXL_ENGINE_RECONCILE_SECS`, so 20 minutes by default) is skipped, with "the snapshot is
  Nm old" in the engine log, until a drain refreshes it: the rules never act on reviews, CI
  or threads the engine has stopped reading. Each decision records the snapshot it was made
  from (`snapshot_taken_at` in its detail).
  Each rule returns an action or a skip with its reason. The executor claims each action in
  the send ledger (`engine_sends`), performs it, and records the decision in
  `engine_actions`.

```mermaid
flowchart LR
    W[Webhooks] --> Q[(engine_work)]
    R[Reconcile timer] --> Q
    N[Nudges: Recheck now, UI merge] --> Q
    Q --> O[Observer]
    O -->|GitHub adapter| F[(GitHub)]
    O --> S[(pr_snapshots)]
    S --> P[Projector] --> T[(Axle's task and PR rows)]
    S --> D[Rules]
    T --> D
    D --> E[Executor]
    E --> L[(engine_sends ledger)]
    E --> X[Effects: notes, wakes, PR comments, retargets, completions, stage moves]
    E --> A[(engine_actions)]
```

The engine itself knows nothing about GitHub. It works on a neutral model (`PrSnapshot`,
`ForgeRepo`) through a `Forge` trait; everything GitHub-specific (GraphQL, REST, webhooks,
the rate budget) is the GitHub adapter. GitHub is the only adapter today. The module map is
in [Architecture](architecture.md#delivery-engine).

## Turn it on

The engine runs whenever the server has a GitHub credential. There is no other switch. It
reads only repositories of projects that have [delivery stages](delivery.md#turn-stages-on)
turned on; a project without stages never causes a request.

**Credentials.** For each repository and purpose (read, or write) Axle picks one credential,
in this order ([GitHub credentials](delivery.md#github-credentials)):

| Credential | Reads | Writes | Set up with |
|---|---|---|---|
| GitHub App installation that covers the repo | yes | yes, unless the project sets `delivery.write_credential` to `pat` | `axl github app create`, or `AXL_GITHUB_APP_ID` and `AXL_GITHUB_APP_PRIVATE_KEY` |
| Stored token | read token | merge token | `axl github token` and `axl github token --merge` |
| Env token | `AXL_GITHUB_TOKEN` | `AXL_GITHUB_MERGE_TOKEN` | the environment |

A read credential is enough for the engine to track delivery. Without a write credential it
still runs, but posts nothing on GitHub: no review requests (the owner's agent is
asked instead), no review-cap comment, no stacked retargets (the agent gets the `gh pr edit`
command) and no **Merge PR**. The App is the recommended setup: one identity, its own rate
limit, and webhooks in the same place ([onboarding](delivery.md#onboarding-with-an-app-or-a-token)).
A credential stored into a server that started with none of its kind is used from the next
restart. `axl github status` shows, per repository, which credential reads and which writes.

**`AXL_SECRET_KEY`.** Needed to store tokens or the App in the database and for repository
webhooks (`?hook=`); without it a stored credential reports `no_secret_key`. Keep the same
key across restarts and upgrades ([configuration](configuration.md#server-axl-serve)).

**Webhooks and the reconcile.** Webhooks make the engine react within seconds; the reconcile
is the safety net. While webhooks are healthy (a verified delivery in the last 24 hours, and
no bad signature or unreadable body since), the engine reconciles every
`AXL_ENGINE_RECONCILE_SECS` (default 600). Otherwise it reconciles every
`AXL_GITHUB_POLL_SECS` (default 90). Point the App's webhook (or a repository webhook) at
`<AXL_PUBLIC_URL>/v1/forge/github/webhook` (or `AXL_GITHUB_WEBHOOK_URL`, when GitHub reaches
the server at another public address); the events to subscribe to are in
[Webhooks](delivery.md#webhooks).

**Settings in the environment** (full rows in [Configuration](configuration.md#server-axl-serve)):

| Variable | Default | For |
|---|---|---|
| `AXL_GITHUB_TOKEN`, `AXL_GITHUB_MERGE_TOKEN` | unset | env read and write tokens |
| `AXL_GITHUB_APP_ID`, `AXL_GITHUB_APP_PRIVATE_KEY` | unset | the GitHub App |
| `AXL_GITHUB_APP_CLIENT_ID`, `AXL_GITHUB_APP_CLIENT_SECRET` | unset | the install callback on a hosted server |
| `AXL_GITHUB_WEBHOOK_SECRET` | unset | the App's webhook secret |
| `AXL_GITHUB_API_URL` | `https://api.github.com` | GitHub Enterprise Server |
| `AXL_ENGINE_RECONCILE_SECS` | `600` | reconcile interval with healthy webhooks |
| `AXL_GITHUB_POLL_SECS` | `90` | reconcile interval without them |
| `AXL_ENGINE_LOG_RETENTION_DAYS` | `30` | how long the engine's logs are kept ([retention](#retention)) |
| `AXL_SECRET_KEY` | unset | sealing stored credentials and webhook secrets |

**Helm.** The chart mounts the env tokens and the secret key from Secrets you create:
`github.tokenSecret`, `github.mergeTokenSecret` and `secretKeySecret`. Everything else (the
App variables, the webhook secret, the intervals) goes in `extraEnv`, with
`valueFrom.secretKeyRef` for the secret ones
([values](deploy/kubernetes.md#values-summary)). With several (Postgres)
replicas the engine's loops run on the elected leader, and the Engine page's runtime figures
are per replica, labelled "this server"
([several replicas](architecture.md#running-more-than-one-replica)).

## The rules

Thirteen built-in rules. Open PRs run through the open-PR rules on each pass. A merged PR is
checked only for the next stage its project enables: Merged, then Released, then Deployed.
After a stage is recorded, its rule stops running; once the final enabled stage is reached,
the PR leaves the linked delivery set. A closed PR that was not merged also leaves that set.
The details of when each rule acts are in
[The delivery engine](delivery.md#the-delivery-engine).

| Rule | Decides | Effect |
|---|---|---|
| `ci_note` | CI is failing on the head | note in the task's thread and a wake, once per head; while every failing check also fails on the default branch's head, a hold instead (`hold_ci_main_red`: an active mark on the head, no note, no wake), and once main is green, one `note_main_fixed` note and wake per held head; the mark is also stopped when the PR failure set no longer remains held by main |
| `blocked_clean_note` | the task is blocked and its PR is clean | note in the task's thread and a wake asking the owner to review the wait, once per head |
| `findings_note` | review threads are unresolved or someone asked for changes | note and a wake, once per set of open feedback; the wake is sent, deferred or skipped, and the task's history shows which (**wake sent**, **wake deferred** or **wake failed**, with why) |
| `review_round` | another review round is due (from `review.reviewer_login`, Codex by default), round 1 is due because the reviewer replied without reviewing or posted nothing within `review.first_round_wait`, or the cap is reached | `review.request_message` comment on the PR (`@codex review` by default, with Axle's attribution line and `<!-- axl:review-request -->` marker, posted as `review.request_as` says) (no write credential, or Codex left Axle's request unanswered: a note asking the owner's agent to post it, once per head); at `review.max_rounds`, the cap comment |
| `stack_retarget` | the PR's stacked parent merged | retarget the PR's base (with `delivery.retarget_stacked` and a write credential), else a note with the command |
| `conflict_note` | the PR conflicts with its base while the task is `claimed` or `delivering` | note and a wake, once per head |
| `dequeue_note` | the open PR was removed from its merge queue (at its current head, with no push since, within 24 hours) while the task is `claimed` or `delivering` | note with GitHub's reason (for failed checks, also the failed jobs and the merge-group run) and a wake, once per removal; for failed checks, once the owner has been away for `work.followup_owner_grace`, also a **Fix merge-queue CI on PR #N** follow-up ([delivery.md](delivery.md#follow-ups-any-agent-can-claim)) |
| `auto_complete` | with `delivery.auto_complete`: the stack is clean, or merged, or a delivering task's PR has unresolved review threads (opened before or after completion) | complete the task, or send it back to `claimed`; besides the rules, the engine's start and every reconcile run the released sweep, which completes a live task whose delivery finished ([Auto-complete](delivery.md#auto-complete)) |
| `stage_merged` | the PR's work landed on the default branch ([how](#guarantees)) and no PR of the stack is open | stage move to Merged |
| `release_stage` | a GitHub release or tag contains the merge commit | stage move to Released, with the version |
| `deploy_stage` | a successful deployment to the required environment contains the merge commit | stage move to Deployed (another environment: a note on the task) |
| `auto_merge` | with `delivery.auto_merge` set to `shadow` or `on`: a delivering task's PR, and the stacked PRs above it, clear every auto-merge gate | `shadow`: records "would merge #A, #B" as a skip. `on`: `merge_stack` (a GitHub stack, up to its top cleared PR) or `merge_pr` (the bottom PR), one attempt per set of heads, plus `note_auto_merge_blocked` once per reason a delivering PR waits, and `dequeue_blocked` (once per head and set of threads) for a PR in the merge queue with review threads at or above `review.blocking_severity` unresolved, and `dequeue_paused` (once per request) for a PR auto-merge queued while `delivery.auto_merge_paused` is on |
| `stack_register` | with `delivery.register_stacks`: the open PR's base is an open PR's branch, in a chain down to the default branch, and GitHub's stacks do not show it right above its parent | create a GitHub stack, add to the parent's, or unstack one that no longer matches (with a write credential), else a note with the `gh stack` commands |
| `stack_order` | with `delivery.register_stacks`: two or more open PRs target one open parent PR's branch (siblings) | an "Order stack: #A and #B on <branch>" task related to the parent PR's task with the facts, and the question with one quick reply per sibling ("#N at the bottom") to the coordinator (the agent holding the parent PR's task, else the siblings' shared parent task's owner, else the human in Needs you); after the answer, a rebase note and wake to each upper PR's owner (the commands addressed to the coordinator, in Needs you for the human, when the upper PR's task has no owner and the coordinator did not create it), a retarget onto the bottom PR's branch once the push shows (its commits, or a cached compare read for a PR with more than 30) or the `gh pr edit` command (addressed to the coordinator the same way), a refusal note for a changed bottom once part of the order is carried out, escalation to the human after `needs_you.escalate_after_hours` without an answer, and the task closed once the order is in place, or cancelled once the set breaks (the parent's merge or close included, and a broken set under an open parent that no open sibling's pass reaches) |
| `pr_checklist` | with `delivery.pr_checklist` (on by default): an open PR linked to a task whose rendered verification checklist differs from the one its `pr_checklist` mark holds at the head | read the PR body and rewrite only the section between `<!-- axl:verification:start -->` and `<!-- axl:verification:end -->` (appended once when there are no markers; never put back once removed), with a write credential. Cosmetic: no gate reads it. An item whose `check` names an extension is ticked from that extension's `pr_checklist_item:<id>` mark at the head (`axle.pr_checklist_item`, [Extra items](delivery.md#extra-items)). See [Verification checklist](delivery.md#verification-checklist) |

Main-red marks use rule `ci_note` and are scoped to the PR head. Their detail contains
`main_red`, `branch`, `failing`, and `active`. Stopping a hold preserves that evidence and
sets `active: false`, `stopped_at` (RFC 3339), and `stop_reason` (`main_fixed` or
`failure_diverged`; the six-hour limit uses `expired`). Older marks without `active` are
treated as active until the engine records the expiry.

Built-in rules always act. `delivery.engine_rules` only matters for an embedder's rules
([Extend it](#extend-it)); an entry for a built-in rule is ignored, and the Engine page says
so. An embedder's rule can opt into merged and closed PRs with `Rule::acts_on_terminal`; by
default, custom rules run on open PRs only.

Each rule declares the snapshot field groups it reads with `Rule::needs` (by default all of
them). While a field a rule needs is marked stale, the rule is not run: it records the skip
"needs a fresh read: <fields>" and the PR is queued for a read, without pulling forward a
read that is backing off. Auto-merge needs every field and acts only on a snapshot no
webhook patched since its last full read.

## Guarantees

**Each effect happens once.** Every action has an idempotency key that names the rule and
what the action is about: the PR (with its forge host) and its head, or the task and the
release or deployment (for example `ci_note:github.com/acme/web#12@<head sha>`). An action
about a task (a note, a completion, a stage move) also carries the task id
(`…:task:<id>`), so a PR moved to another task acts again for that task; a GitHub write (a
review request, the cap comment, a retarget) is once per PR. The executor:

1. **claims** the key in `engine_sends` in one guarded write, with a two-minute lease;
2. **sends** the effect;
3. **finishes** the claim as sent, skipped or failed.

A key that is already sent, held by another attempt, waiting for its retry or given up is
recorded and not sent. A claim whose lease ran out (the server stopped between sending and
finishing) is taken over, and the performer first checks whether the earlier attempt's effect
already landed. A stage move whose follow-up signal failed is finished on the next pass.

**Retries and give-up.** A failed send is retried after 1, 2, 4, … minutes, at most an hour
apart, and given up after 6 attempts (an auto-merge whose failure can clear without a push
keeps retrying, an hour apart, while `auto_merge` still decides it). It stays on the Activity tab as **failed** with its
error class, recorded once: later passes neither record it again nor pick a done task up
again to replay a given-up stage move. A later decision about something new (a new head, a new release) has its own key
and is tried afresh.

**Reads back off too.** A failed work item is retried at the forge's reset time for rate
limits, after `max(reconcile, 15 min)` for credential, permission and not-found errors, and
otherwise after 60 s doubling to at most 30 minutes.

**Gone PRs rest.** A linked PR its repository no longer has (GitHub answers "not found"
for the number while the repository itself is readable, e.g. a deleted PR) is marked gone
(`pr_gone`) instead of being read on every pass. The reconcile then skips it, and the rules
do not act on its last snapshot, until the mark is 24 hours old, when it is read once more.
A webhook naming the PR, **Recheck now** or a task change reads it at once, and a read that
finds it again clears the mark. Marks and clears are ordered by when their read started, so
an older read never undoes a newer one. A repository the credential cannot see is not a gone
PR: it fails with `not_found` as before.

**Failed file reads are retried.** A PR whose files could not be read keeps its patch hash
unknown and records when the read failed (`patch_failed_at`); an open PR at the same head
reads its files again once that is 10 minutes old, so a PR whose files read keeps failing
costs one read per interval. A patch unknown by nature (a file GitHub shows no patch for, more than 3 000 files) is
not read again until the head moves.

**A pass that cannot be stored is read again.** A repository with more open PRs than one
pass reads (100) is read in rotation, each pass going on from where the last one stopped.
If the observer cannot store a pass's PRs, the rotation is put back, so the next pass reads
those pages again instead of skipping them.

Merge commit ranges are stored as unique `(path, start, end)` rows. Repeated diff sections
can contain the same range; duplicate rows are collapsed at the store boundary so one bad
snapshot cannot roll back the observation. Store failures still fail the pass and remain
retryable by reconciliation.

**Rate budget.** Each credential has its own lane: four requests in flight at most, and a
budget of `delivery.github_budget_percent` (default 60 %) of what GitHub reported remaining
at the start of each rate window, for GraphQL and REST separately. When the share is spent
the lane waits for the reset (`budget_capped`), so the engine never eats the budget your
agents' own `gh` calls use. Within the share, **background** reads stop at 75 %: reconcile
work, and a repository pass's secondary reads whatever queued it (stacks, recent changes,
linked PRs read one by one, except on an owner's Recheck or a task change, landing checks, releases and
deployments). The last 25 % stays
for webhook, rule and manual work, so a busy reconcile never holds back a webhook or a
**Recheck now**.

**Conditional REST reads.** Every REST read (recent changes, stacks, releases, tags,
deployments, `pulls/{n}`, `pulls?head=&base=`, compares and PR files) keeps the answer and
its `ETag` in memory, per credential and URL (about 16 MiB across all credentials, least
recently used first out). The next read of that URL with the same credential sends
`If-None-Match`; when GitHub answers `304 Not Modified` the engine uses the kept answer and
spends nothing of the share, since GitHub does not count a 304 against the rate limit. The
304's rate headers still move the window. GraphQL has no conditional requests, so GraphQL
reads are unchanged. GitHub varies ETags on the `Authorization` header and App installation
tokens rotate hourly, so the hit rate is measured: Health shows each credential's free
answers out of its conditional requests. The cache starts empty on every restart. A row
holding a read-path word this release does not know reads with that word skipped, not as an
error, so older releases remain readable.

**Every read says where it came from.** Each observation records its origin (and a
webhook's event and delivery id) and the read paths it used (`graphql`, `rest`, and
`rest304` for a free 304 answer); each snapshot carries that source, and each decision made
from it records it too. Older rows say `not recorded`. The Activity page's source filter
includes each read path, and a 304 answer appears as the **REST 304** chip. A decision made
on a snapshot a webhook patched (below) has the read path `patch`, shown as **webhook
patch**.

**Webhook patches.** A `pull_request` delivery that closes, merges, reopens, pushes to,
marks ready or draft, retargets (an edited base), or enqueues or dequeues a PR states that
PR's state, draft flag, head and base outright. The webhook's worker (the
`webhook-deliveries` job, which works each delivery after the request has answered GitHub)
writes those fields onto the stored snapshot directly, with no forge read, and projects the PR's rows; the next rule
pass acts on it. A merge reaches the Merged stage without any GitHub request.

Check, review and merge-group deliveries patch the one item they name, on an open PR only:

- **`check_run`, `status`:** the check at the PR's current head, keyed by name and source
  (the GitHub App, none for a commit status), is added or updated; a finished check never
  goes back to pending from a payload (a re-run is seen by the read). GitHub's combined
  result is not in the payload, so the checks are marked stale and `ci_note` and the other
  rules that read checks wait for the read ("needs a fresh read: checks"). A check at an
  older commit of the PR is ignored; one at a commit Axle has not seen marks the head and
  checks stale. A `check_suite` names no single check: it only marks the checks stale.
  `status` names no PR: it patches the open PRs whose stored head is that commit.
- **`pull_request_review`:** the review is added or updated by its id (a dismissed review
  stays dismissed), and the review threads are marked stale. A new review also leaves the
  reviews stale (its comment count, which a reviewer's round reads, is not in the payload),
  and reviews already stale stay so.
- **`merge_group`:** the PR the group's branch names gets its entry state: awaiting checks
  when the group forms, waiting again when it is invalidated, out of the queue when it is
  dequeued (the removal stays unknown, so `dequeue_note` waits for the read that supplies
  its id) or merged (the state waits for the merge). The queue itself stays stale until a
  read (a group payload cannot be ordered against a later re-entry), and so do the position
  and the other members.
- **Shadow rollup.** Each patched check also derives the combined result from the stored
  checks (any failing: failing; else any pending: pending; else passing). Nothing acts on
  it yet: a full read compares it with GitHub's and counts it as the `rollup` drift field,
  which decides whether a later release can trust it. A snapshot keeps the last 20 patches;
  when an older check or review patch is folded out of that history, the checks (or
  reviews) are marked stale and the next read judges neither those items nor the rollup.

- **Order.** A payload whose `updated_at` is newer than the snapshot's writes the fields it
  changes; an older one is ignored; one in the same second that states other values marks
  them stale instead of guessing. A merged snapshot is never patched again.
- **What it makes unknown.** A new head marks the commits, files, checks and mergeability
  stale; a new base branch, or a new tip of the base (a merge included), the commits, files
  and mergeability. A queue entry leaves its position
  unknown, and a queue exit its removal reason (never made up). A rule that needs a stale
  field waits for a read ([rules](#the-rules)); while the head, base or commits are stale the
  projector does not restack or retarget and leaves the PR row at its old head, and a merge
  is not recorded for follow-ups until the files are read.
- **Reads.** The delivery still queues a read for a PR it could not patch in full: no stored
  snapshot, a field left stale, or a write that lost to a concurrent one three times. A
  delivery patches at most 10 PRs; the rest stay reads.
- **A read and a patch at once.** Each snapshot row has a revision, and a patch and a full
  read both write under it (a compare-and-swap). A full read that started before a patch
  arrived applies that patch again on top of what it read, under the same ordering, so the
  patch is not lost (a check or review patch is not kept: its field stays stale until the
  next read); a read that started after it replaces it. A merge's follow-up record is
  written in the same transaction as its snapshot, so only the winning write records one, and
  a failed write records nothing that a retry would skip.
- **Drift.** A full read that started after a patch judges each field the patch wrote:
  **confirmed** when it read the same value, **corrected** when not. The Health tab counts
  patched, confirmed and corrected fields per field and event over 7 days; the counters are
  kept as long as the engine log (`AXL_ENGINE_LOG_RETENTION_DAYS`).

**Failures stay where they happen.** A rate limit or a rejected credential stops only the
repositories that credential serves. A repository GitHub does not show (`not_found`,
`missing_permission`) waits on its own; the others go on. A projector error on one PR does
not stop the other PRs of the same read. Executor work is serialized per repository. Nothing
is lost while paused: the next good read sees the current state.

**Landing is what the default branch holds.** `stage_merged`, `auto_complete` (for a merged
stack) and the release and deploy compares all ask the same question: did this merged PR's
work reach the default branch, and with which commit? It is decided in two steps:

1. **The stack walk.** A PR merged into the default branch landed with its merge commit. A
   PR merged into a stack parent's branch follows the parents the engine has stored: an
   open parent means it follows that PR until it merges; a chain of merged parents that
   reaches the default branch means it landed with the last parent's merge commit.
2. **What GitHub says.** When the walk does not reach the default branch (no stored parent
   for the branch it merged into, because no task links that PR or it merged before the
   engine started; a parent closed without merging; or a merge into the parent's branch
   after the parent merged, as a merge queue does when it lands a stack in one batch), the
   observer reads, for each linked merged PR, whether the default branch contains the PR's
   merge commit (`compare`) and which PR from the branch it merged into merged into the
   default branch (`pulls?head=…&base=…`). Contained means landed, with the PR's own merge
   commit, at the time of the first such PR merged after it (else its own merge time). Not
   contained, but a PR from that branch merged into the default branch after it (a squash
   or rebase merge rewrites the commits): landed with that PR's merge commit. Neither: the
   skip names why, and a failed read says "couldn't verify landing: <class>" rather than
   guessing.

The answer is kept on the PR's snapshot for its merge commit and default branch only. Once it
says landed it is final and not read again; otherwise it is read again at most once a
minute, at most ten PRs per repository read, and not at all for a PR merged more than 14
days ago. A failed read stays on its own PR. A PR read again on its own (a webhook) keeps
the answer.

## Operate it

### The Engine page

**Engine** (`/ui/engine`) is read-only ([Web UI](web-ui.md#engine)). It has two tabs:

- **Health**: the status line, the work queue (with each item's origin), the repositories
  (with the last observe's source), queue-removal counts by structured reason, failures by
  class, observes by origin and the budget per credential (spent by class, and the reserve
  left for webhook, rule and manual work). Queue-removal counts
  cover distinct `dequeue_note` action keys first recorded in the last 24 hours; they are not
  a count of every removal GitHub reports.
- **Activity**: every rule's decision per PR and head, its reason, outcome (**done**,
  **failed** with its error class and next attempt, **skipped**, **pending (retrying)** for an
  action not sent yet, **not sent (shadow)** for an embedder's rule that only records), the
  credential used, the source of the snapshot it decided on, and how often the same decision
  was reached. Filter by repository, PR, rule, outcome, credential and source. The task page shows the same per PR under "What Axle did and why".

The Shadow tab is gone (`/ui/engine/shadow` redirects to Activity). An embedder's
recorded-only rules show on Activity as **not sent (shadow)**. Because the legacy poller has
no counterpart for those rules, Axle does not write comparison rows for them to
`engine_shadow_diffs`; the table remains for comparable rules and is pruned with the log.

**Healthy looks like this:** the status line says `running · acts for every delivery rule`,
the reconcile says `webhooks healthy` (if you set them up), the work queue is short with no
**retrying** or **lease expired** rows that stay, every repository's last observe is **ok**,
and Failures is near zero for the last 24 hours. `Off here: this process has no GitHub
credential; no engine pass recorded` means this server has no credential and no engine has
stored a pass (a stored pass is reported even on a server without a credential). Only the leader runs the engine (never a `web` pod), so the line
reports whether an engine runs anywhere in the deployment, from the last reconcile pass an
engine stored, the same on every server: `Running on <host> (<role>), last pass …` while that
pass is within 3 × `AXL_ENGINE_RECONCILE_SECS`, `No engine pass since … (expected every …s)`
with a **stale** chip when it is older (the engine stopped, or no replica holds the leader
lease), and `No engine pass recorded yet` before the first. `(this page: web process)` says
which server rendered the page.

Elsewhere: a warn banner under the top bar and a health line in each project's **Delivery**
panel ([Health](delivery.md#health)), `axl github status` per repository, and the metric
`axl_tick_seconds{loop="delivery_engine"}` for pass timing
([metrics](configuration.md#metrics)). The engine logs to stderr, on lines that start
`axl: github: engine:`.

### Over HTTP and the CLI

Everything the Engine page shows is also served as JSON under `/v1/engine/*`
([HTTP API](http-api.md#delivery-engine-v1engine)), paged with a cursor, and printed by
`axl engine activity|shadow|rules` ([CLI](cli.md#axl-engine)). The owner sets an
embedder's rule to `engine` or `shadow` with `PUT /v1/engine/rules/{rule}` or `axl engine
set-rule`; built-in rules cannot be changed. `POST /v1/engine/actions` performs an
embedder's custom action by hand, once per `Idempotency-Key`.

The rules response and `axl engine rules` include each rule's description and the settings
that affect it. Project delivery stages are listed separately from settings. Custom rules
without metadata use a neutral description and an empty settings list.

### Failure classes

The class shows on the Health tab (failed observes), the Activity tab (failed sends) and the
work queue.

| Class | Means | Do |
|---|---|---|
| `no_credential` | no credential covers the repository | configure one ([Turn it on](#turn-it-on)) |
| `no_write_credential` | an action that writes to GitHub found no write credential | install the App with write access, store a merge token (`axl github token --merge`) or set `AXL_GITHUB_MERGE_TOKEN` |
| `invalid_credential` | GitHub rejected the token | store a new one; a rejected stored token stays invalid until you do |
| `missing_permission` | the credential lacks a permission ("App missing Pull requests: write") | grant it ([the token](delivery.md#the-token), [the merge token](delivery.md#the-merge-token)) |
| `not_found` | the credential cannot see the repository (a PR the repository no longer has is marked gone instead, see [Guarantees](#guarantees)) | add the repository to the token or the App installation |
| `installation_suspended`, `installation_missing` | the App installation is suspended or was removed | unsuspend or reinstall the App on GitHub |
| `rate_limited`, `secondary_limit` | GitHub's limits | wait for the reset; set up webhooks so the reconcile runs every 10 minutes; use the App for its own limit |
| `budget_capped` | the engine's share is spent (or, for reconcile and secondary reads, 75 % of it) | normally nothing; the lane resumes at the reset |
| `key_mismatch`, `no_secret_key` | a stored credential was sealed under another `AXL_SECRET_KEY`, or the key is unset | restore the original key, or store the credential again |
| `token_mint_failed`, `app_auth_failed`, `app_key_invalid` | the App's key or ID is wrong, or GitHub would not mint a token | check `AXL_GITHUB_APP_ID` and the private key |
| `transient`, `query`, `decode` | GitHub unreachable, a GraphQL error, or an unreadable answer | retried with backoff; persistent ones are worth a bug report |
| `panic` | the observer panicked on the item (logged); what it stored before is still projected | retried with backoff; worth a bug report |

Axle never falls back to the next credential when the chosen one fails; it reports the
failure by name, so fix that credential.

### Retention

Once an hour the engine deletes, in batches, rows older than `AXL_ENGINE_LOG_RETENTION_DAYS`
(default 30; `0` keeps them forever): decisions (`engine_actions`), snapshots
(`pr_snapshots`), shadow comparisons (`engine_shadow_diffs`) and the observe log
(`engine_observations`). Webhook delivery ids and health counts follow the same setting. The
send ledger (`engine_sends`) and the review marks (`engine_marks`) are not pruned: they are
what keeps an effect from being sent twice.

## Upgrade from a poller-era release

A server before 0.2.0 delivered through the old GitHub poller and ran the engine alongside
it. Before you deploy 0.2.0, check the old server's **Shadow** tab (a 0.1.x page, removed since): it should show no
unexplained difference for any rule ([upgrading](delivery.md#the-delivery-engine)).

On its first start the new server:

- **backfills** what the old poller already did (its review marks, and every note, review
  request, completion or stage it made for the same decision) into the marks and the send
  ledger, so nothing is asked or posted twice; the log says
  `axl: github: engine: backfilled N marks and sends`. The backfill also runs on every
  pass, keeping rows that exist;
- re-applies each project's stages once, repairing delivering tasks already parked at their
  final stage (the poller did this once per process);
- reads each open PR's changed files once more over REST, since snapshots from before did not
  keep a full file list;
- warns at startup for each of `AXL_ENGINE_SHADOW`, `AXL_ENGINE_RULES_FORCE_POLLER` and
  `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` that is still set: they are no longer read. Remove them
  (in Helm, from `extraEnv`).

Also changed:

- The `axl_github_cycle_*` metrics are gone; the `github_poller` tick loop is now
  `delivery_engine` in `axl_tick_seconds`.
- `delivery.engine_rules` entries for built-in rules are ignored; `poller` reads as `shadow`.
- The poller's "skipped wake" log row for an owner's own review replies is no longer written.
  The behaviour is the same: no note, no wake.
- Left in place for a later cleanup: the `github_etags` table, the frozen
  `task_prs.review_cursor` and `review_comment_cursor` columns, and the old shadow rows
  (pruned by retention).

## Extend it

For embedders (a crate that uses `axle` as a library). Each hook goes on `AppState` and
defaults to the built-in behaviour:

- **Rules:** `AppState::with_engine_rules(RuleRegistry)`. Start from
  `RuleRegistry::builtin()` and `register` a `Rule` (`id`, `label`, a pure `decide`). An
  embedder's rule only records (shown on the Activity tab as **not sent (shadow)**) until `delivery.engine_rules` sets it to `engine`,
  per project or in your defaults, for example `acme.ping=engine`.
- **Actions:** a rule returns `ActionKind::Custom { kind, payload }`;
  `AppState::with_action_handlers(ActionHandlers)` registers an `ActionHandler` per kind.
  Custom actions go through the same send ledger.
- **Snapshot facts:** `AppState::with_observer_extensions(...)` adds `ObserverExtension`s
  that attach extra facts to each snapshot (`PrSnapshot::extra`) for your rules to read.
  The key `registry` is Axle's own: its observer holds registry
  [fact providers'](extensions.md#remote-facts-and-actions) facts there, and an embedder's
  extension with that key is refused.
- **Driving it yourself:** `Engine::from_state` builds a scope's engine; `Engine::tick_once`
  runs one pass and `Engine::next_wake_in` says when queued work is next due.

The contracts are in [Extending the engine](architecture.md#extending-the-engine) and
[Extension points](architecture.md#extension-points).
