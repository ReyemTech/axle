# Board: one Shipping column — design

Task: `axl-e4ef9e57`. Approved by the owner on 2026-11-30.

## Problem

The board shows one column per delivery stage (In PR, Merged, Released, Deployed) between
Review and Done. Unfiltered, that is the union of every project's enabled stages, so up to
four columns take most of the width and are usually empty.

## Design

A new setting, `ui.board_delivery_layout`:

| Value | Board |
|---|---|
| `single` (new built-in default) | One **Shipping** column between Review and Done. |
| `stages` | One column per delivery stage, exactly as today. |

It is a `Choice` key, `per_project: true`, enforced, edited on the Settings page like
`ui.board_column_cap`: a project's value applies on its filtered board, the owner's value on
the unfiltered board.

### Single mode

- **Shipping** holds every `delivering` task the stage columns would show, plus the tasks of
  projects with no delivery stage column (today's `stranded`, which stages mode still puts in
  Review). It sits between Review and Done; Done stays its own column.
- The column exists when the board has at least one stage column to replace or at least one
  delivering task. A board with neither keeps today's five columns.
- **Order:** cards that need the human first: In PR tasks (awaiting the owner's merge) and
  tasks with urgent mail (the same `urgent` set `columns()` uses). Then the rest in stage
  order: merged, released, deployed, then stranded. Ties keep today's order (the store's
  order within a stage). The sort is stable.
- **Tags:** each card gets a text tag saying what it waits on, by the furthest stage the task
  has reached (not the column it would sit in, which can lag behind on a project that skips
  stages):

  | Furthest stage | Tag |
  |---|---|
  | none or `in_pr` | `needs your merge` |
  | `merged` | `merged · waiting for release` |
  | `released` | `released · waiting for deploy` |
  | `deployed` | `deployed` |
  | project has no stage column (stranded) | `shipping` |

  The wording mirrors the stage columns' empty sentences ("Nothing waiting for …").
- **Cap and expand:** Shipping is capped by `ui.board_column_cap` with **Show N more** /
  **Show top N**, like Open to Review. Its expand key is `delivering` (the column's
  `data-status`, which the board's JS already reads to keep expanded columns).
- **Empty text:** "Nothing shipping. Work with a linked PR waits here until it is merged,
  released and deployed."
- Compact and detailed cards both show the tag; live SSE updates keep it; the Key panel
  explains the tags.

### Tag styling (DESIGN.md)

A text chip, always with its words. `needs your merge` uses the warn chip (amber soft fill,
waiting on you, like "plan awaiting you"); the other tags use the quiet outline chip
(muted text, rule border, like `merged 2h ago`). No colour or glyph carries meaning alone.

### Live updates

A card's live re-render (`task-<id>` SSE frame) does not know the viewer's board layout, so
the card always carries the tag there, and CSS shows `.ship-tag` only inside the Shipping
column. The full board render emits the tag only in single mode, so stages mode markup is
unchanged.

### Addition (owner, 2026-11-30): claimed tasks with an open PR

Agents keep a task claimed through its review rounds, so every PR under review sat in
Claimed. In **both** layouts, a top-level `claimed` task with an open linked PR (state open,
not merged) whose project has delivery stages is shown where a delivering task in PR would
be: in Shipping (single) or the In PR column (stages; if the board has no column at or below
In PR it stays in Claimed). It is not shown in Claimed. Its tag is `PR open · agent working`,
distinct from `needs your merge`. Order in Shipping: needs your merge and urgent first, then
`PR open · agent working`, then merged, released, deployed, stranded. Blocked and review tasks
stay in their own columns (waiting on someone matters more than having a PR). Task status
does not change: this is board placement only. A project without delivery stages keeps such
a task in Claimed, because a PR does not drive its delivery.

## Approaches

- **A. A single sorted column (picked).** One column, ordered by need-you then stage, each
  card tagged. Narrowest board, the human's merges float to the top.
- **B. Grouped headings inside one column (rejected).** Sub-headings per stage inside
  Shipping rebuild the stage columns inside one column: the same empty sections, vertically,
  and a cap that has to split across groups.
- **C. A layout switch (kept, as the setting).** Owners who like the stage columns keep them
  with `ui.board_delivery_layout = stages`.

## Out of scope

Changes to delivery stages themselves, the task page's stage panel, and the compact card
fragment's missing PR chip on live refresh (existing behaviour).
