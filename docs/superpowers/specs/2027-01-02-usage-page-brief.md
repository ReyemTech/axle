# Usage page: UX brief (React step 0b)

Epic `axl-e33fb271`, step 0b (`axl-cefef987`). The first page the React UI takes over,
`/ui/usage`, per `2027-01-02-react-web-ui-design.md` (redesign loop, section 8).

## The job of the screen

Answer "what did my agents spend, and on what?" at a glance: the total over a range, how it
moved day by day, and which project, model, harness or host it went to. It is read-only and
visited now and then, not watched all day, so it trades the classic page's filter density for
a page that reads on a phone too.

## What the classic page shows, and where its data comes from

The classic page (`src/ui/usage.rs`, `templates/usage.html`) reads `UsageService::summary`
directly, with every filter in the query string:

| Part | Classic |
|---|---|
| Filters | Range (today, 7 days, 30 days, all, custom From/To dates), project, agents, harnesses, hosts (multi), billing, model, task id, group by (project, task, feature, agent, harness, host, account, model, day) |
| Totals | Input, output, cache write, cache read, API-equivalent cost, of which subscription (est.), unattributed (no task) |
| Heatmap | Last 12 months, tokens per UTC day by quartile, ignoring the range |
| Breakdown | One row per group value: requests, four token kinds, cost, share bar |
| Over time | Per UTC day (per hour for Today), tokens and cost, a bar against the busiest day |

The operator API had only `GET /v1/operator/usage`: the total and by project over the last
`days` (at most 90). That covers neither the per-day series nor any other dimension, nor the
subscription estimate.

**Route added:** `GET /v1/operator/usage/breakdown?days=&group=` (`teammate`), calling the
same `UsageService::summary` as the classic handler: one row per UTC day (oldest first) or per
project, model, harness or host (most expensive first), `days` up to 366. `UsageView` gained
`estimated_cost_micros` (additive). API test: `http_operator::usage_breakdown_by_day_and_model`.

## What the classic page gets wrong

- Eleven filter fields above the fold push the answer below it; on a phone the form is a
  screen and a half before any number.
- The heatmap is 53 columns of 11px cells: it scrolls sideways on a phone and its amounts are
  in `title` tooltips, which a touch screen cannot open.
- Exact figures live in `title` attributes only (hover-only).
- The breakdown table is nine columns wide; on a phone it scrolls sideways.

## Redesign direction

- **Head**: title, one line of what the numbers are (UTC days, API prices, subscription
  estimated). Actions per The State-Driven Actions Rule: **Refresh** (primary) and **Open the
  classic page**; on a phone, Refresh plus **More actions**.
- **Two filters only**, Range (7, 30, 90 days, 12 months) and Group by (project, model,
  harness, host), both in the query string (`?days=30&group=model`) so a view bookmarks. The
  rest of the classic filters stay on the classic page for now (`?classic=1`).
- **Totals** as a StatGrid of labelled figures, exact counts written under them in words
  (nothing hover-only); two columns on a phone.
- **Per day**: a bar chart of tokens per UTC day that stretches to its container (SVG, no
  library), named with the range's sum, and the same days as a DataTable, newest first. It
  replaces the heatmap for the chosen range; the 12-month view is the 365-day range.
- **By dimension**: a DataTable, most expensive first, with each row's share of cost in
  words. Under 640px both tables reflow into row cards (first column the title, the rest
  label and value).
- **States**: loading says "Loading…", an empty range says "No usage in this range.", a
  failed read says "Usage could not be read" with the server's words. No partial numbers.
- **Density target**: on a 1440px screen the totals, the chart and the top ten rows fit
  without scrolling; on a 390px phone the totals and the chart fit in the first screen.

## Gaps left for later

- Agent, task, feature and account groupings: their keys are ids, and the operator API has
  no name lookup for agents yet.
- The classic filters (agents, hosts, billing, model, task, custom dates) and the hourly
  Today view.
- Live refresh from the event stream (shell step 1); today the page reads on load and on
  Refresh.
