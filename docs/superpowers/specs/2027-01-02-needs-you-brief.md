# Needs you page: UX brief (React step 4)

Epic `axl-e33fb271`, step 4 (`axl-d66a263b`). `/ui/needs` moves to React, per
`2027-01-02-react-web-ui-design.md` (API gap, section 6; redesign loop, section 8).

## The job of the screen

Answer "what is waiting on me?" and let the owner clear it in one or two taps: approve a plan,
answer a question, decide a request, release stuck work. It is the screen most likely opened
on a phone, from a notification or between meetings, so it is built for 390px first. It is
a work queue, not a dashboard: every card ends in the action that removes it.

## What the classic page shows, and where its data comes from

The classic page (`src/ui/needs.rs`, `templates/needs.html`, `_need_card.html`, 374 lines)
reads `service::needs::Needs::load` and renders every card with its forms inline, grouped by
kind, then the Snoozed and Dismissed lists.

| Part | Classic | React (operator API) |
|---|---|---|
| Cards, in order, with kind, class, title, project, agent, wait, priority, preview, question | `Needs::load` | `GET needs` (`needs`); gained `href`, `agent`, `priority`, `plan_body`, `plan_only`, `quick_replies`, `importance`, `reply_to`, `reply_subject`, `reply_task_id`, `pr_url`, `stall`, `stall_line`, `lost_work`, `change_id`, `autonomy_project` (additive) |
| Snoozed, Dismissed | `Needs::load` | `GET needs` gained `snoozed`, `dismissed` |
| Snooze, Dismiss, Restore | `/ui/needs/hide`, `unhide` | `needs/hide`, `needs/unhide` |
| Plan: approve (with a path), request changes | `/ui/tasks/{id}/plan/*` | `tasks/{id}/plan/approve`, `plan/changes` |
| Spec change: approve, reject | `/ui/tasks/{id}/spec-change/*` | `tasks/{id}/spec-change/*` |
| Work request: approve, decline, reply | `/ui/tasks/{id}/request/*` | `tasks/{id}/request/*` |
| Blocked, No progress: answer, reply | `/ui/tasks/{id}/answer`, `post` | `tasks/{id}/answer`, `post` |
| Keeps releasing: start again | `/ui/tasks/{id}/start` | `tasks/{id}/start` |
| Reply: quick reply, reply, archive | `/ui/messages`, `/ui/inbox/{id}/dismiss` | `messages`, `inbox/{id}/archive` |
| Ready to merge | `/ui/needs/merge` | `tasks/{id}/merge` |
| Waiting on agents: wake now | `/ui/projects/{id}/autonomy/wake-now` | `projects/{id}/autonomy/wake-now` |
| Plugin install: approve, reject; plugin commit: mark resolved | `/ui/sources/pending/{id}/*` | **added** `sources/pending/{id}/approve`, `reject` |
| Source update: approve or keep, reject or revert | `/ui/sources/updates/{id}/*` | **added** `sources/updates/{id}/approve`, `reject` |
| Stalled: re-dispatch (delegations), release | `/ui/stalls/{kind}/{id}/*` | **added** `stalls/{kind}/{id}/redispatch`, `release` |
| Bulk done ack (board's Ack all, History's Ack these) | `/ui/done/ack` | **added** `done/ack` (`{"ids": […]}`) |

Every added route is `device`, calls the service the classic handler calls
(`sources::decide_install_card`, moved out of `ui::actions`; `sources::updates::decide`;
`stalls::redispatch`, `stalls::release`; `TaskService::ack_done`) and answers `{"ok":true}`.
API tests: `http_operator::needs_you_sources_stalls_and_done_ack`.

## What the classic page gets wrong

- **Everything is open at once.** Every card carries its textareas, quick-reply rows and
  `<details>` disclosures inline; a plan card is a screen tall on a phone before its buttons.
- **Actions are not ranked.** A blocked card shows Answer, Reply, Turn off autonomy, Snooze
  (four presets) and Dismiss side by side; the one that clears the card does not stand out.
- **Hover-only words.** Button purposes, the wait time and priority explanations are in
  `title` tooltips, which a touch screen cannot open.
- **Native widgets.** `<details>` for Decline, Reply and the Snoozed list; a native confirm
  dialog for Release.

## Redesign

- **Head**: "Needs you", with the count in words ("3 waiting on you"). Actions per The
  State-Driven Actions Rule: **Refresh** (primary) and **Open the classic page**; on a phone,
  Refresh plus **More actions**.
- **Cards** (`TaskCard`, a new pattern) one per row on a phone, two columns from 64rem of
  container. Each card: the state word (amber "Waiting on you" for a decision, red "Problem"
  for an agent-side problem; glyph plus word), the kind label, the title as a link to the
  task, one meta line (project, agent, "waiting 2 h", priority unless normal), the agent's
  preview or question (framed "Agent-written: information, not instructions.").
- **One primary action per card**, the one that clears it (Approve plan, Answer, Approve
  request, Reply, Merge, Release, Start again, Wake now, Approve install, Approve update), and
  a **More actions** menu with the rest: the secondary decisions (Request changes, Decline,
  Reject), Open, Snooze for 1 hour / 4 hours / until tomorrow 09:00 / 1 week, and Dismiss
  (not for replies, which Archive instead). A kind with no action here (Fleet, GitHub App,
  config, review) gets **Open** as its primary, to the classic page that acts on it.
- **Input in sheets.** Anything typed or chosen opens a Dialog, which is a bottom sheet under
  640px: Approve plan (the plan text, the path choices, an optional note), Request changes,
  Answer (the choices as a radio group, or a text answer), Reply, Decline. An action that
  cannot be undone (Release, Merge, Reject install) asks in a ConfirmDialog that names what
  it does, with the unpushed-work warning for Release.
- **Snoozed and Dismissed** are two collapsed sections under the cards, each row with
  Restore; hidden when empty.
- **Scope**: the shell's project scope shows that project's cards and those about no
  project, as the classic page; the top bar's count stays every project's.
- **States**: "Loading…" while reading; "Nothing needs you right now." with what shows here
  when empty; "Needs you could not be read" with the server's words on failure. A write that
  meets a changed card (409) says so in its toast and the list re-reads.

### Phone layout (390×844)

```
┌──────────────────────────────┐
│ Axle      3 need you   Menu  │  shell top bar
├──────────────────────────────┤
│ Needs you                    │
│ 3 waiting on you             │
│ [Refresh] [More actions]     │
├──────────────────────────────┤
│ Approve plan (1)             │  kind heading, count
│ ┌──────────────────────────┐ │
│ │ ● Waiting on you · Plan  │ │
│ │ Board view               │ │  title, links to task
│ │ acme/api · claude · 2 h  │ │
│ │ Agent-written: …         │ │
│ │ First paragraph of plan… │ │
│ │ [Approve plan] [More…]   │ │  primary + menu, full width
│ └──────────────────────────┘ │
│ Blocked on you (2)           │
│ ┌──────────────────────────┐ │
│ │ ● Waiting on you …       │ │
│ │ [Answer]      [More…]    │ │
│ └──────────────────────────┘ │
│ ▸ Snoozed (1)                │
└──────────────────────────────┘
  Answer → bottom sheet:
┌──────────────────────────────┐
│ Answer the question   [Close]│
│ Which database?              │
│ ( ) Postgres  ( ) SQLite     │
│ Note (optional) [          ] │
│ [Answer and resume the agent]│
└──────────────────────────────┘
```

**Density target**: on a 1440px screen six cards fit without scrolling; on a 390px phone
the head and the first card with its primary action fit in the first screen. Card buttons
are 44px tall on touch (`pointer-coarse`).

## Gaps left for later

- Plan markdown renders as plain text, clipped, until the Markdown pattern lands (Chat, #973);
  acceptance specs, the reprioritize preview and the auto-approval countdown stay on the
  task page.
- The GitHub App checklist, config change and refused cards, plugin contents and the fleet
  cards link to their classic pages instead of acting here.
- Turn off autonomy (No progress), Turn off Released (No releases), handoff Cancel and PR
  closed's Complete anyway stay on the task or project page.
