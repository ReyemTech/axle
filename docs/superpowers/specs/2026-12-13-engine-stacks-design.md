# Engine stacks: register stacked PRs as GitHub stacks

Tasks `axl-f81e8380` (the plan, v2, approved) and its four phases, `axl-2fc79eb9` (phase 1)
onward. Written against `origin/main` at `421d6a53` (2026-12-13).

## Problem

Agents open PRs whose base is another open PR's head branch (a stack, see
`2026-12-02-pr-stacks-design.md`). Axle follows those stacks itself: it orders a task's PRs by
base branch, records cross-task stack parents, gives restack advice instead of rebase advice
and retargets a child after its parent merges (`stack_retarget`). But nothing registers them
as a **GitHub stack**, so GitHub shows them as unrelated PRs, offers no stack navigation and
no atomic stack merge, and the owner stacks them by hand with `gh stack`.

GitHub has a REST API for stacks (the one the `gh stack` extension uses). The engine already
reads every open PR of a repository each pass and holds a write credential; it can keep
GitHub's stacks in step with the base-branch chains it sees.

## Goals

1. The engine knows, for every PR it observes, whether GitHub has it in a stack, which one,
   and where (phase 1).
2. When a chain of open PRs (each based on the one below, the bottom on the trunk) is not
   registered, the engine registers it; when a chain grows on top, it adds to it; when a
   registered stack no longer matches the chain, it unstacks it so it can be registered again
   (phase 2).
3. Sibling PRs (two open PRs on the same parent branch), which GitHub's linear stacks cannot
   hold, are put in one order by a coordinator instead of left out (phase 3).
4. The agent-facing restack notes shrink once GitHub shows the stack (phase 4).

Non-goals: merging a stack from Axle (the auto-merge work owns that; the endpoint is recorded
below), pushing or rebasing branches, forges other than GitHub.

## API evidence

| Call | Shape | Evidence |
|---|---|---|
| `GET /repos/{o}/{r}/stacks?pull_request=N` | `[]` or `[stack]` | **Confirmed live** on github.com (`ReyemTech/axle`, 2026-12-13): `[]` for a PR in no stack. |
| `GET /repos/{o}/{r}/stacks?per_page=&page=` | array of stacks, highest number first, open and closed alike; `Link` header with `rel="next"` | **Confirmed live**: 7 pages of 5 on `ReyemTech/axle`. `state=open` is ignored (closed stacks still returned). |
| stack object | `{"id","number","node_id","url","base":{"ref"},"open","created_at","pull_requests":[{"number","state","draft","merged_at","head":{"ref","sha"}}]}`, PRs bottom to top | **Confirmed live**. A merged PR is `state: "closed"` with `merged_at`; a fully merged stack is `open: false`. |
| `POST /repos/{o}/{r}/stacks` | body `{"pull_requests":[n1,n2,…]}` bottom to top; answers the stack, whose `pull_requests` entries are **full PR objects** (`url`, `id`, `number`, `head {ref, sha, repo}`, `base {ref, sha, repo}`, …) rather than the list's short form | **Confirmed live** by the coordinator on `ReyemTech/axle` (2026-12-13, its own PRs #352, #353 → stack #354, `base.ref: main`, `open: true`). Also gh-stack's `CreateStack` (`internal/github/github.go` at `80b6d6e`, 2026-11-16): "at least two … must form a valid base-to-head chain". `RemoteStack` reads both forms (it needs only `number` per PR). |
| `POST /repos/{o}/{r}/stacks/{number}/add` | body `{"pull_requests":[…]}`, only the new PRs, from the current top upward; answers the stack | **Inferred** from gh-stack's `AddToStack`. |
| `POST /repos/{o}/{r}/stacks/{number}/unstack` | no body; `204` when the stack is gone, `200` with the remaining stack when merged or queued PRs stay in it | **Inferred** from gh-stack's `Unstack` ("GitHub decides which pull requests can be unstacked. Merged or queued PRs remain"). |
| `GET /repos/{o}/{r}/stacks/{number}` | one stack | Inferred (gh-stack `GetStack`); not used. |
| Stack merge | `PUT /repos/{o}/{r}/pulls/{n}/merge-async` with `{"merge_method"?: "merge"\|"squash"\|"rebase", "merge_action": "default"\|"direct_merge"\|"merge_queue"}`; for a stacked PR it merges every member up to and including `n`. `200` merged, `202` accepted with a `uuid`; poll `GET …/merge-async/{uuid}`. `404`: not available; `409`: a request already exists; `400`: no longer mergeable. | **Inferred** from gh-stack's `MergeStackAsync` (`internal/github/merge_async.go`). Axle's `GithubClient::merge_async` already calls this route for single PRs without `merge_action`; the auto-merge work adds `merge_action` and the stack semantics. Not built here. |

Error classes, from the API's behaviour and gh-stack's handling: `404` on the list means
stacks are not enabled for the repository (gh-stack: "A 404 response indicates stacked PRs are
not enabled"), or the credential cannot see it; `422` a request GitHub did not accept (not a
chain, a PR already stacked, merged or closed); `403` a credential without the permission.
Which App permission the writes need is **unconfirmed**; `Pull requests: write` is the likely
one, and phase 2 must verify it on a test repository before it is turned on anywhere.

**Axle's own code sent no POST to a real repository**; the one live create above was made by
hand. Every request shape lives in one module,
`src/delivery/github/stacks.rs` (paths, the `StackPulls` body, the `RemoteStack` response),
so a correction is one edit.

## Phase 1 (this change): plumbing

- **Wire module** `delivery::github::stacks`: the paths, the request body, the response
  types, `Unstacked { Dissolved, Remaining(stack) }`.
- **Write client** (`GithubClient`): `stack_for_pr` (read credential), `create_stack`,
  `add_to_stack`, `unstack` (write credential: `TokenPurpose::Merge`, which follows
  `delivery.write_credential`, the App first, then the merge token, exactly as `retarget`).
  Errors are `StackError { Unavailable (404), Invalid (400/422), Forbidden { credential }
  (403 without a rate limit), Gh(GhError) }`, with stable classes `stacks_unavailable`,
  `stack_invalid`, `forbidden` or the forge error's own. GitHub's message is never passed on.
  The base retarget the rule may need already exists (`GithubClient::retarget`, used by
  `stack_retarget`); no new one.
- **Forge read**: `Forge::stacks(repo) -> Option<StackList>` (default `None`), implemented by
  the GitHub adapter as up to `STACK_PAGES` (2) list pages of 100 through the engine's
  transport (the read credential, its permits, backoff and budget). A `404` on the first page
  is `None`.
- **Model**: `PrSnapshot.stack: Option<StackView>`, `StackView { read_at, membership:
  Option<StackMembership> }`, `StackMembership { number, position (1 = bottom), size, open,
  members (bottom to top) }`. Kept in the snapshot JSON (`pr_snapshots.snapshot`), so **no
  migration**. The extra wrapper keeps three states apart, which phase 2 needs before it
  creates anything: not read (`None`), read and in no stack (`membership: None`), read and in
  one.
- **Observation**: one list read per repository pass (not one per PR), right after
  `observe_repo`; it fills the open PRs and the linked merged or closed PRs read in the same
  item (the list holds closed stacks too). A PR in more than one listed stack takes the open
  one. A PR an incomplete list (page cap) does not name gets no new view. A failed read is
  logged (`engine: stacks host/path: class: …`) and never fails the item. A PR item (webhook,
  nudge) reads no list; every snapshot without a view carries the stored one, whose `read_at`
  says its age.
- **Budget**: one REST request per repository per reconcile pass (two past 100 stacks), no
  GraphQL cost. No conditional request: the engine transport has no ETag cache.

## Phase 2: the `stack_register` rule and `delivery.register_stacks`

A new engine rule, `stack_register`, per open PR, owned by the engine, behind a new project
setting **`delivery.register_stacks`** (`off` default, `on`). It also needs a write credential
(as `delivery.retarget_stacked`); without one it does nothing (no command note: registering
is a convenience, not a fix).

The chain of an open PR: follow base branches down through open PRs of the same repository
to the trunk (a PR whose base is the default branch, or a branch no open PR has as head), and
up through the single open PR based on each head. Act only on the **bottom** PR of a chain,
so one chain takes one action per pass. Skip unless every member's snapshot has a stack view
read within one reconcile interval.

| Case | Seen | Action |
|---|---|---|
| A | chain of ≥ 2, none in an open stack | `create_stack(chain)` |
| B | the bottom k in open stack S in the same order, more above | `add_to_stack(S, the rest)` |
| C | open stack S equals the chain | satisfied |
| D | open stack S differs (order changed, a member retargeted out, a sibling inserted) | `unstack(S)`; the next pass is case A |
| E | members of the chain in different open stacks | `unstack` the upper one, then B |
| F | a sibling (two open PRs on one head) | phase 3; until then, skip with the reason |
| G | the chain is 1 PR | nothing (GitHub needs two) |

Idempotency keys: `stack_register:{repo}#{pr}:create:{members}:{since}`,
`…:add:{S}:{members}:{since}`, `…:unstack:{S}:{since}`, where `{since}` (ms) is when the
membership the decision read was first observed (`StackView::since`, kept by the observer
while later reads show the same membership; the PR's view, for an add the stack's top
parent's). An unchanged stack keeps its key, so a note is posted once and a refused write is
not retried past its policy; a changed chain is a new action; a replay of a lost send finds
the forge already matching (case C, `satisfied_replaying`); and a stack dissolved later (a new
membership, a new `since`) can be registered again. An unstack is sent only while the fresh
read shows the stack exactly as the decision read it, the PR is still open, the member below
it has not merged, and the PR's base still disagrees with the stack; a changed stack defers
the send (the same key tries again) instead of finishing it.
Errors: `stacks_unavailable` turns the rule off for the repository until the next restart (one
log line); `stack_invalid` is recorded and not retried for the same key; `forbidden` names
the credential on the engine page like the retarget's permission errors.

Interaction with `stack_retarget`: a retarget after a parent merged changes the chain; GitHub
keeps merged members in the stack (case C stays true with the merged member at the bottom),
so no unstack is needed for that. Phase 2 must test this on a scratch repository.

## Phase 3: sibling ordering by a coordinator

Two open PRs on the same parent head cannot both be in GitHub's linear stack. Rather than
leaving both out, a coordinator (the task owner's agent for one task, the human owner across
tasks) picks an order: Axle sends one note to the coordinator naming the siblings with
`options` (each order, plus "leave unstacked"); the answer is stored as an engine mark
(`stack_order:{repo}:{parent}`), and the agent restacks the later sibling onto the earlier one
(`gh stack rebase` / `git rebase --onto`). Once the branches form a chain, phase 2 registers
it. No branch is ever rewritten by Axle. A setting, `delivery.stack_siblings`
(`ask` default, `skip`), turns the question off.

## Phase 4: shorter agent notes

Once a PR's snapshot shows it in an open GitHub stack, the restack and retarget notes drop
the paragraphs that explain the stack (GitHub's UI shows it) and keep the command lines. The
conflict note for a stacked child points at `gh stack rebase` only. The notes' tests pin the
shorter text.

## Settings summary

| Key | Values | Phase |
|---|---|---|
| `delivery.register_stacks` | `off` (default), `on` | 2 |
| `delivery.stack_siblings` | `ask` (default), `skip` | 3 |
| `delivery.write_credential` | existing; the stack writes use it | 1 |

## Testing

- Phase 1: the wire module parses the live JSON; the stub serves the list, by-PR, create,
  add and unstack endpoints; each client call is tested for success, `404`, `422`, `403` and a
  rate limit, and for which credential it sends; the observer stores membership from one list
  read per pass, carries the stored view on a failed or incomplete read.
- Phase 2: rule tests per case (A–G) on hand-built snapshots; an executor test against the
  stub; a manual check on a scratch repository before the setting is documented as usable.
