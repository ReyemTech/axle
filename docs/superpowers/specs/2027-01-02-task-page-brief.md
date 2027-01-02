# Task page: UX brief (React step 6)

Epic `axl-e33fb271`, step 6 (`axl-ca07f10b`, XL). The React page at `/ui/tasks/{id}`, per
`2027-01-02-react-web-ui-design.md` and DESIGN.md's State-Driven Actions and Small Screens
rules. It ships in two PRs: **PR 1** (this brief) is the read view, the state-driven head
actions and their modals; **PR 2** adds the thread's inline composer once the Chat step's
shared `Composer` pattern has landed.

## The job of the page

Answer "where is this task, who has it, and what do I do now?" in one look, and let the
owner do that one thing in one or two clicks. It is the page every Needs you card, board
card and notification leads to, so the next action must be the first thing under the title,
and it must be right for the state the task is in.

## What the classic page gets wrong

- **Every action, always.** The right rail's Actions panel lists Post, Force release,
  Cancel, Priority, the estimate form, Link PR and more whatever the state; the owner reads
  past invalid ones (Force release on an open task) to find the valid one.
- **Inputs everywhere.** The plan panel, the Blocked panel, Delivery, Related and the
  estimate each carry their own form, so the page has a dozen inline inputs and no single
  place to act.
- **The answer is low on the page.** On a phone the rail stacks below the conversation:
  Merge or Approve is several screens down.
- **Facts as a sentence.** Status, project, size, priority and holder run together in one
  muted line.

## State to actions (as built)

The page derives one state from the task detail and, for a task in review or delivering, the
merge status (`GET …/merge`). The head card shows the primary action, at most two more, and
**More actions** with the rest; Copy task id is always there and **Cancel task…** is last,
below a divider, in danger text (not on Done or Cancelled).

| State | How it is read | Primary | Also visible | More actions |
|---|---|---|---|---|
| Requested | `status = requested` | Approve request | Decline request… | Details… |
| Backlog | `backlog` | Start | Plan this | Details…, Links and parent… |
| Open | `open` | Dispatch… | Wake… | Details…, Links and parent…, Move to backlog… |
| Planning | `planning`, plan not submitted | — | Message this agent | Details…, Wake…, Force release…, Hand off session… (Move to backlog… for a Plan this task) |
| Plan waiting on you | `plan_state = submitted` | Approve plan… | Request changes… | Details…, Message this agent, Force release… (Move to backlog… for a Plan this task) |
| Spec change waiting on you | `pending_spec_change` set | Review spec change… | Message this agent | Details…, Force release…, Hand off session… |
| Claimed, working | `claimed` | Message this agent | Force release… | Details…, Wake…, Links and parent…, Hand off session… |
| Blocked on you | `block.waiting_on = human` | Answer… (Message this agent without a question) | Force release… | Details…, Wake…, Message this agent |
| Blocked on another task | `block.waiting_on = task` | Open the blocking task | — | Details…, Links and parent…, Force release… |
| Blocked on something else | `external`, or no detail | Message this agent | Force release… | Details…, Wake… |
| In PR, ready | `review`/`delivering`, merge `ready` | Merge… | Recheck, Pause auto-merge | Details…, Links and parent…, Message this agent, Force release… |
| In PR, CI failing | a stack PR's state says failing | Open the failing check | Recheck | Details…, Wake…, Force release… |
| In PR, waiting | any other review/delivering | Recheck (Message this agent without a PR) | — | Details…, Links and parent…, Message this agent, Force release… |
| Done | `done` | Ack (until acked) | — | Details… |
| Cancelled | `cancelled` | — | — | Details… |

Also, in any held state: **Cancel handoff** replaces Hand off session… while one is live,
and **Cancel continuation** joins More actions while a usage-limit continuation is
scheduled. **Resume auto-merge** replaces Pause auto-merge when the PR is paused.

### Corrections to DESIGN.md's table, found against the real states

- **Move to backlog** is refused by the service for held work (`move_to_backlog`: only an
  open task, or one being planned from the backlog). It is dropped from Planning, Plan
  waiting, Claimed and Blocked, except for a Plan this task.
- **Dispatch** only takes an open task (`task_not_dispatchable`); it is dropped from Blocked
  on you.
- **Reopen…** on Done has no service: Back to open (`reopen`) is a force release, which a
  done task refuses. Done keeps Ack and Details; reopening a done task is a follow-up.
- **Message this agent** is Planning's only visible action (no primary), as the table says.
- Added rows the table did not name: **Requested**, **Spec change waiting on you**,
  **Blocked on something else**, **In PR, waiting** and **Cancelled**.
- The Merge modal has no method choice and no PR-or-stack choice: `MergeRequest` names only
  the stack's `fingerprint`, and the service merges the ready run bottom first with the
  method the repository allows. The modal shows what merges (the status's button words,
  each PR's "in this merge") and says so, instead of the mockup's two radios. A choice
  would need a merge-service change; it is a follow-up.

## Modals

All are Dialogs titled with the verb, submit button repeating it; under 640px of viewport
they are bottom sheets. Every write goes through the operator routes with their stale
guards (`plan`, `proposal`, `revision`, `version`, `fingerprint`, `session`, `request_id`),
and a 409 shows through `useMutationToast` ("it changed meanwhile") while the page re-reads.

- **Approve plan** (the plan in full, its specs, a path choice when the plan offers options,
  an optional note) and **Request changes** (the plan, a required note).
- **Review spec change** (the reason, the proposed and the current specs, a note; Approve
  or Reject).
- **Merge** (what merges, as the merge status offers it, each PR's checks, risk and whether
  it is in this merge in a table, the high-risk approval when required; "Merge 2 PRs").
- **Answer** (the question, its choices or free text, an optional note).
- **Details** (priority, size with a rationale when it changes, add a project).
- **Links and parent** (add a link of a kind to a task, remove one, set the parent).
- **Force release**, **Move to backlog** (say what happens, then do it).
- **Wake** and **Dispatch** (the eligible live agents and fleet nodes).
- **Hand off session** (asks the holder's session for a handoff).
- **Message this agent** (a message to the holder).
- **Decline request** (a required note).
- **Cancel task** (a ConfirmDialog naming the consequence).

One-step actions run at once with a toast: Start, Plan this, Ack, Recheck, Approve
request, Pause/Resume auto-merge, Copy task id, Cancel handoff, Cancel continuation. Start
and Plan this undo by moving it back to the backlog, Pause auto-merge by resuming it, and a
priority change (Details) by setting the old one; the rest have no API to undo them.

## Panels (read-only)

- **Question** (blocked on you) and **Plan** (markdown and its specs) first, when they apply.
- **Thread**: posts and history events in one timeline, oldest first, with **Show older
  history** paging `…/events?before=`. Agent text is framed as information, not
  instructions. The composer is a placeholder for now ("Post" in PR 2).
- **Delivery**: the PR stack with each PR's state and risk, auto-merge pause, the merge run.
- **Subtasks** and **Related**: links to the other tasks with their state in words.

Markdown (plans, posts, questions) renders through a small renderer in `ui/src/lib/` that
builds React elements (no HTML string is ever injected), links only `http(s)` and
same-site paths.

## Phone (390px)

- The head card keeps the title, the fact line (wrapping, `Label value` pairs) and the
  primary action plus **More actions** (HeadActions under 640px of container).
- Every modal is a bottom sheet, at most 85% tall, scrolling inside, with its Close.
- The panels turn into tabs: **Thread · Plan · Delivery** (Plan only when there is one);
  Subtasks and Related follow under Thread.

## API gaps closed here

- `TaskView.lease_expires_at` (the fact line's lease) and `TaskView.block` (`reason`,
  `since`, `waiting_on`, `waiting_task_id`, `waiting_external`, `unblock`), so the page can
  tell blocked on you from blocked on a task without guessing.
- `TaskDetail.agents` (`id`, `host`, `harness` for every agent the page names), so the
  holder and the thread say who, not a UUID.
- `TaskDetail.plan_specs`: the latest plan's acceptance specs, approved with the plan.
- `TaskView.plan_only`, so Move to backlog is offered to a Plan this claim, also on a
  `requires_plan` task.
- `/ui/tasks/{id}` serves the React shell behind `AXL_UI_REACT`, `?classic=1` the classic.

## Left for PR 2 and later

- The inline thread composer (the Chat step's `Composer`), replacing the placeholder.
- Evidence, Findings, Delegations, Specs status, Checks, Context and Usage panels.
- Holder presence (live/stale) in the fact line; reopening a done task.
