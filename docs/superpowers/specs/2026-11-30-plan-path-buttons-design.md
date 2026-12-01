# Plan path buttons

Task `axl-99eb796e`. When a plan offers several paths, the human approves one with a single
click: one primary button per path.

## Problem

A plan that ends with "which path?" got its lettered options as small secondary quick
replies next to a primary **Approve plan**, so the obvious click approved the plan without a
choice. Paths written in other common shapes (tables, `Option A:`, `Path 1:`) were not
recognised at all, and an agent had no way to name the paths explicitly.

## Design

1. **Explicit `options` on `task_propose_plan`.** Optional, 2 to 4 labels of at most 80
   characters, checked with `check_options` (the quick-reply rules); an invalid set is
   refused with `options: <why>`. `TaskService::propose_plan` takes
   `options: Option<Vec<String>>`: an explicit, non-empty set wins; otherwise
   `plan_options(&plan)` reads them from the text. There is no `/v1` route for plans, so
   only the MCP tool changes. The tool description and the installed Axle instructions get
   one line: "When a plan offers paths, pass them as `options` on task_propose_plan."
2. **Wider `plan_options`.** Besides lettered lines it reads:
   - table rows whose first non-empty cell is a letter (or `Option A`):
     `| **A** | Do X | … |` reads as `A — Do X` (the first non-empty cell after it); header
     and `|---|` rows are ignored;
   - `Option A: …`, `Option A — …` and headings `### Option A: …`, `### A) …`;
   - `Option 1: …` and `Path 1: …`, numbered only with the keyword, kept numbered
     (`1 — …`). Bare numbered lists never count: plans use them for steps.

   Existing rules hold: the last run counts, letters and numbers do not continue each
   other's runs, 2 to 4 options, labels cut to 80 characters.
3. **UI** (task page and the Needs you card). With options, each is a primary submit button
   **Approve &lt;option&gt;** in the existing choose form (`name=option`, value the option
   itself, so the approval note is unchanged), under the group label **Paths in this
   plan:**; the plain approve button becomes the secondary **Approve as written**; the
   note box and **Request changes** stay. Without options nothing changes (**Approve plan**
   stays primary). Every button is labelled in words; no glyph or colour carries meaning
   alone.

No store or migration change: options were already stored on the plan message.

## Tests

- Parser unit tests for each new shape, plus negatives: numbered steps, a table header
  row, one option, five options, `Option Alpha`, mixed letters and numbers.
- Service (`store_matrix!`) and MCP tests: explicit options override parsed ones, an empty
  set falls back to parsing, invalid sets are refused and leave the plan under review.
- UI tests: path buttons are primary and labelled `Approve …`, the plain approval is the
  secondary **Approve as written**, approving with a path records it, and approving as
  written approves without a choice.
