# React UI step 3: the Backlog (brief)

Task `axl-255e85ba`, epic `axl-e33fb271` (`2027-01-02-react-web-ui-design.md`, step 3).

## The job of the screen

The Backlog holds the work no agent may touch until the owner presses **Start**. Its job is
triage: read what is parked (plan, blockers, epic progress, who filed it), put it in order,
and move some of it on (**Start**, **Plan this**), one task or many at once.

What is wrong with the classic one (`templates/backlog.html`, `src/ui/backlog.rs`):
- **Every row carries its own four to six buttons** (Plan this, Start, Move up, Move down,
  Clear rank), so a 40-row backlog is a wall of buttons and the facts are hard to scan.
- **No sorting and no columns.** The facts are a run of inline chips; you cannot sort by
  priority or age, only filter by text through the top bar.
- **Bulk goes to another page**: Start selected opens a review page, then a result page, then
  a link back. Three loads for one decision.
- **An epic's subtasks hide in a native `<details>`**, and drag to reorder has no phone
  equivalent beyond the Move buttons.

## The redesign direction

- **One dense table of parked work** on the shared `DataTable`: order (the rank the owner set),
  title with short id and facts (priority when not normal, blockers, docs, "Parked by Axle"),
  plan, epic progress, created by and age. Sortable by order, title, priority and age;
  a **Filter** field narrows by title, id or fact. An epic's parked subtasks follow it,
  indented and selectable. **Started or being planned** is a second, read-only table above.
- **Actions live in the PageHead card** (The State-Driven Actions Rule), driven by the
  selection, never on the rows:
  - nothing selected: **Refresh** and **Open the classic page**;
  - one task: its valid actions only: **Start** (primary; a confirm naming the count when it
    starts subtasks too), **Plan this** when no plan is approved, and **More actions**:
    Move up, Move down, Clear rank, Open the task;
  - two or more: **Start N tasks…** and **Request N plans…**, each opening a confirm that
    lists what the server's preview says each will do and what it skips, then one toast with
    the count ("3 started, 1 skipped"). **Clear selection** in More actions.
- Every state in words; the checkbox is the only control in a row, the title a link.
- Stale writes (409) get the shared toast and the list re-reads; live updates come from the
  event stream (`task.changed` re-reads the backlog).

## Phone (360 to 430px)

- The table reflows into one card per row (DataTable's container query): title first, the
  facts as label and value.
- **Select mode**: a **Select** button in the head (or a long press on a card) shows a
  checkbox on each card; **Done** leaves it.
- While anything is selected a **sticky bottom bar** says "2 selected" and holds the same
  actions as the head (primary plus **More actions**), so the thumb never travels up.
- The confirm dialogs are bottom sheets, as every dialog under 640px.

## Data and routes

| Need | Route |
|---|---|
| The backlog in sections, rows and children, in order, with the classic page's facts | **new** `GET /operator/backlog?project=` (the classic page's read, moved to `service::backlog`) |
| Move up, Move down, Clear rank | **new** `POST /operator/tasks/{id}/rank` (`service::rank`, as the classic rank form) |
| Start, Plan this on one task | `POST /operator/tasks/{id}/start`, `…/plan-this` |
| What a bulk action would do | `GET /operator/backlog/bulk?action=&ids=` |
| Start or plan several | `POST /operator/backlog/bulk` (idempotent on `request_id`) |
| Project names | `GET /operator/projects` |
| Live | `task.changed` on `/operator/events` |

Kept on the classic page for now: drag to reorder (Move up and Move down cover it) and
**Show all** past 200 rows (the new route returns every row).
