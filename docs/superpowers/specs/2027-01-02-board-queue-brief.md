# Board and Queue: UX brief (React step 8)

Epic `axl-e33fb271`, step 8 (`axl-7f4d2674`). `/ui/board` and `/ui/board/queue` move to the
React UI, on step 7's operator endpoints (`GET /v1/operator/board`, `GET /v1/operator/queue`,
`POST /v1/operator/queue/rank`, #969), per `2027-01-02-react-web-ui-design.md`.

## The job of the screen

- **Board:** "where is every piece of work, and what waits on me?" It is the control room's
  main view, open all day on a second screen and glanced at from a phone. The owner reads the
  columns left to right (Open, Claimed, Blocked, Review, Shipping or the stage columns, Done)
  and steps in on one card: send it back to Open, park it in the Backlog, push a delivery on,
  or close it.
- **Queue:** "what will autonomy pick next?" Open tasks by priority, each group in pick order,
  and the owner's one lever on it: move a task up or down within its priority.

## What the classic pages show, and where their data comes from

| Part | Classic | React, from |
|---|---|---|
| Columns | `views::board` and `board_columns.html`: five status columns, one Shipping column (or one per stage with `ui.board_delivery_layout = stages`), Done | `GET /v1/operator/board?project=&priority=`: `columns[]` in order, `stage_columns` |
| Column cap | `ui.board_column_cap` cards, then "Show more" (a `?expand=` round trip) | `cap` on the Board; expanding is client-side |
| Open's lanes | Requested (work requests) above, Gated (held by a `blocked-by`) below | `requested[]`, `gated[]` on the Open column |
| Done head | "N unseen", Ack all, History | `done.unseen`, `done.auto_unseen` |
| Card | Title, short id, state, project pill, priority chip, urgent mail, blocked by, lease, delivery tags, owner | `task`, `urgent`, `blocked_by`, `stage`, `waiting_for`, `in_pr`, `lease` |
| Priority filter | Segmented Any / Urgent / High / Normal / Low | `priority` query |
| Project | The remembered scope cookie | The shell's scope (`useScope`) as `project` |
| Queue | `queue::queue_page`: groups by priority, each row's reason, Move up, Move down, Clear rank, drag (`static/queue.js`) | `GET /v1/operator/queue?project=`: `groups[].items[]` with `reason`, `ranked`, `unblocks` |
| Rank | `POST /ui/tasks/{id}/rank` (form, htmx swap of the group) | `POST /v1/operator/queue/rank`: `after`/`before` (a drop), `position` (`top`, `up`, `down`), `clear`; answers `position` of `of` |
| Card moves | None on the board: each state change is on the task page | `POST /v1/operator/tasks/{id}/reopen`, `/backlog`, `/mark-done`, `/advance` |

**Routes touched:** no operator route changes; step 7's cover both pages. `/ui/board` and
`/ui/board/queue` serve the React shell unless `?classic=1` or `AXL_UI_REACT=off`, wired as
`/ui/usage` is (`ui::react::page`). The classic Queue's live refresh asks for `classic=1`
itself, so it keeps swapping its own groups instead of being sent to React.

## What the classic pages get wrong

- **The board does not fit a phone.** Five to nine columns at 86vw each, with mandatory snap,
  is a sideways scroll through screens of columns with no count of what is off screen.
- **No way to move a card from the board.** Every state change is two navigations away, on
  the task page, though the board is where the owner sees what needs to move.
- **Queue drag is mouse-only and its fallback is buried.** Move up and Move down are there,
  but no Move to top, and a task twenty rows down takes twenty presses.
- **Hover-only words**: blocked-by titles, the Key, a truncated compact title live in `title`
  attributes or a `<details>` popover.
- **Show more is a page load** (`?expand=`), losing the scroll position.

## Redesign direction

### Board, desktop (640px and wider)

- **Head:** title, one line of what the board is, **Refresh** and **Open the Queue** (primary:
  the Queue is the board's other view), **Open the classic page**; a **Priority** SelectField
  under it (Any first), kept in the query string (`?priority=high`) so a view bookmarks.
- **Columns** as the classic band: a horizontal grid, each column at least 15rem, scrolling
  sideways. The head names the column and its count in words (`Blocked · 2 cards`; Done:
  `N unseen`). Each column shows `cap` cards, then **Show N more** (client-side, no reload).
  Open shows its Requested lane above and its Gated lane below, each under its own heading.
  An empty column says so ("Nothing blocked.").
- **Card:** title (link to the task page), short id (mono), the state glyph with its word
  (`StateLabel`; never the glyph alone), the project as `org › repo` on an all-projects
  board, then text chips in words: `urgent priority`/`high priority`/`low priority`, `urgent
  mail`, `blocked by axl-…`, `waiting for merged`, `PR open · agent working`, `lease 12m
  left`.
- **Move to…** on every card that has a valid move. It opens the **Move** sheet (below).
  There is no drag between board columns: a column is a state, and only some states are a
  valid target from each card, so the sheet lists exactly those and says what each does.

### The Move sheet (desktop, phone, keyboard)

A Dialog titled `Move "<task title>"`, a bottom sheet under 640px. One labelled button per
valid target, each with a line saying what it does, then **Close**. Only the moves the
server can make from the card's state are offered (The State-Driven Actions Rule):

| Card | Offered |
|---|---|
| Open (not a work request) | **Move to Backlog** (parks it; no agent starts it), **Move to Done** (complete anyway) |
| Work request | none (Approve or Decline on Needs you) |
| Planning | **Move to Open** (releases the planner's claim); planned from the Backlog (`plan_only`), also **Move to Backlog** |
| Claimed, Blocked, Review, claimed with an open PR | **Move to Open** (releases the claim), **Move to Done** |
| Delivering | **Move to the next stage** (advance), **Move to Open**, **Move to Done** (skips the remaining stages) |
| Done | none (no button) |

The sheet's buttons post at once; a toast says what moved or the server's words ("it changed
meanwhile" on a 409). The board re-reads on the answer and on `task.changed` events.

### Board, phone (under 640px): two layouts, one default

Both are built, switched by `?phone=list` or `?phone=columns` (a dev flag for the preview;
the owner picks, then the other goes).

- **(a) One column at a time** (Trello, Jira): a segmented switcher of every column with its
  count in words (`Blocked 2`), above a row of full-width columns with snap scrolling; a swipe
  moves to the next column and the switcher follows, a tap on the switcher scrolls there.
- **(b) A list grouped by status** (Linear, GitHub Projects): one section per column, in
  board order, each a collapsible group headed by its name and count (`Blocked · 2 cards`).
  Groups with cards open, empty ones closed, Done closed; each group keeps the cap and Show
  more.

**Default: (b), the grouped list.** The phone's job is triage at a glance: "is anything
blocked, in review, or waiting for my merge?" The list answers it in one vertical scroll
with every group's count visible at once; (a) shows one column and hides the rest behind a
sideways gesture, so a blocked card is two swipes from sight. The list keeps density (cards
in full width, no 86vw gutters), needs no gesture a screen reader or keyboard user lacks, and
reads as headings and lists. (a) stays for owners who work one column at a time.

**No drag on touch, anywhere.** Each card's **Move to…** opens the same sheet, at 44px
targets.

### Queue (desktop and phone)

- **Head:** title, a line on what decides the order, **Refresh** (primary), **Open the board**,
  **Open the classic page**.
- **One section per priority** (`Urgent priority · 3 tasks`), each an ordered list: number,
  title link, short id, project on an all-projects Queue, the `reason` in words (`3 tasks wait
  on it`, `ranked by you`).
- **Mouse and keyboard drag** on a labelled handle (`Drag to reorder: <title>`; dnd-kit, Space to lift,
  arrows, Space to drop, its live region announces each step). A drop posts its new
  neighbours (`after`/`before`).
- **Move to top**, **Move up**, **Move down** as buttons on every row, only where valid (no
  Move up on the first row, no Move down on the last), and **Clear rank** on a ranked row.
  They are the touch and the plain keyboard path; after a move, focus stays on the moved row.
  The toast says where it went: "now 2 of 5 in high priority".
- **Phone:** the same list, one column; the buttons wrap under the title at 44px. No handle
  on touch (no touch sensor).
- A drop or move is optimistic; a 409 `queue_changed` re-reads the Queue and says so.

### States

Loading says "Loading the board…" / "Loading the Queue…"; a failed read says "The board could
not be read" with the server's words; an empty Queue says "No open tasks." with a link back to
the board.

## Density target

On a 1440px screen six columns and their first five cards fit without a horizontal scroll;
on a 390px phone the grouped list shows every group's head and count within two screens.

## Gaps left for later

- The owner's name on a card (the Board gives `owner_agent_id` only), the live lease meter,
  subtask stations, the Shipping merge tags (`Ready to merge`, CI chips: the Board API does
  not carry the GitHub readings yet) and the Key.
- Ack and Ack all on Done, New task, the autonomy chip, the Needs you strip, density
  switching on the board itself (the shell's Display covers it).
- Drag between board columns on desktop (the sheet is the one path for now).
- Queue search (`Filter this page`).
