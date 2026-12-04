# Needs you, step 3: a compact strip and a full Needs you page — implementation plan

> Step 3 of 4 of `docs/superpowers/specs/2026-12-04-needs-you-triage-design.md`
> (task axl-e61fb19c), sections "Compact strip (B)" and "Full page (B)", and answer 9.
> Stacked on step 2 (PR #164, `feat/axl-13aaa703-grace-period`). Snooze and dismiss are
> step 4.

**Goal:** Needs you on the Board and Overview is one line that counts what waits by kind,
and opens in place into one compact row per card with its primary action. The full cards
(plan text, reply boxes, every action) move to a new page, `/ui/needs`, grouped by kind.

**Architecture:**

- `needs_you()` still builds the cards. A `Needs` wrapper orders them by kind (each kind
  where its first card was, cards of a kind in their order) and gives the template the
  per-kind counts (`Need::count_label`) and the groups.
- `/ui/needs-you` stays the live fragment (answer 9). With `back=/ui/board` or `back=/ui/`
  it renders the strip; with `back=/ui/needs` it renders the full page's cards, so the page
  refreshes itself the same way.
- The strip is a `<details data-needs-strip>` inside the `#needs-you` region. `app.js`
  remembers its open state in `localStorage` (try/catch) and restores it after every swap;
  the strip's own `details` no longer counts as a draft, so the refresh still runs while it
  is open, and an open row reply still defers it (`data-keep-drafts`).
- `back=/ui/needs` is accepted by every Needs-you action and returns to `/ui/needs`; the
  board and overview keep returning to `#needs-you`.
- Nav gains "Needs you" with the count; the top bar's "N need you" links to `/ui/needs`.

## Tasks (tests first in each)

### 1. The strip (`tests/ui/needs.rs`)

- Tests: a board and the overview with a plan, a work request and two CI failures render one
  summary line, "Needs you 4 · 1 plan · 1 work request · 2 CI failing", no plan text and no
  textarea outside a row's reply disclosure; compact rows carry Approve plan, Approve
  request, Reply (blocked, opens a form posting to the thread) and Open the PR. Empty: the
  region is hidden.
- `Needs`, `Need::count_label`, `_needs_you.html` rewritten as the strip; CSS for the strip
  and rows (DESIGN.md tokens, light and dark).

### 2. The full page (`tests/ui/needs.rs`)

- Tests: `/ui/needs` shows the full cards grouped by kind with group headings and counts,
  its region re-fetches `/ui/needs-you?back=/ui/needs`; an approve posted with
  `back=/ui/needs` redirects to `/ui/needs`; empty state says nothing waits.
- `needs.html`, `_need_card.html` (today's card, moved), `_needs_full.html`, the route, the
  handler, `back` in `actions.rs` through one helper.

### 3. Navigation (`tests/ui/needs.rs`)

- Tests: the nav has "Needs you" with the count and `aria-current` on the page; the pulse's
  "N need you" links to `/ui/needs`.

### 4. Existing tests and docs

- Tests that read full cards from the board read them from `/ui/needs`; tests of the board
  strip read the compact rows. `docs/web-ui.md` and DESIGN.md's Needs you section.

### 5. Verify

- `cargo test --test ui`, targeted tests, `cargo fmt --check`, clippy with `pg-tests`.
