# Web UI rework: audit and redesign spec

Task: `axl-ea8e92d3` · Status: **proposal, waiting on the owner's decisions (section F)** · No
application code changes in this branch.

The self-hosted web UI is the owner's console. The hosted SaaS gets its own React front end, so
this spec optimises for one technical owner on a second screen, keeps the server-rendered
askama + htmx stack, and holds to `PRODUCT.md` and `DESIGN.md`: density is a feature,
legibility over minimalism, no glyph or colour alone, light and dark themes, strict CSP, no
build step.

**Contents**

- [Summary](#summary)
- [How the audit was run](#how-the-audit-was-run)
- [1. Inventory](#1-inventory)
- [2. Findings](#2-findings)
- [A. Interaction model](#a-interaction-model)
- [B. Component system](#b-component-system)
- [C. Navigation and information architecture](#c-navigation-and-information-architecture)
- [D. Page redesigns](#d-page-redesigns)
- [E. Phased rollout](#e-phased-rollout)
- [F. Decisions for the owner](#f-decisions-for-the-owner)
- [Project-wide improvements](#project-wide-improvements)

## Summary

- **Clicks are slow for three reasons, and only one is the full reload.** Every page builds
  the whole Needs you list just to print the top bar's count (138 store calls, ~52 ms on the
  seed). Pages ship uncompressed (board **746 KB**, 22 KB gzipped). Every click reloads the
  document, revalidates 4 static files and reopens the SSE stream.
- **Recommendation: htmx done properly, not websockets and not an SPA.** That means
  `hx-boost` with content-only renders, out-of-band top bar updates pushed once per event over
  the existing SSE, the preload extension, compression and cacheable assets. Target: a click
  lands in **≤ 60 ms on loopback and ≤ 150 ms over the network**, against 65–233 ms today on
  loopback with no network cost at all.
- **There is no component layer.** The templates have no askama macros. There are 26 partials
  with implicit variable contracts, 83 hand-written CSRF fields, the project pill written out 24
  times and 7 different project pickers. That is why the board's switcher changed and Settings'
  did not (theme 6).
- **The new IA has 4 primary items, not 11:** Home, Needs you, Board, Activity. Everything else
  goes under "More" in two groups, with a global project scope in the bar and a ⌘K palette.
- **Rollout: 6 PRs.** Components and shell come first and change no visuals, then transport,
  then nav, then the pages.

## How the audit was run

| What | How |
|---|---|
| Build | `cargo build --release` at `95d2f4f1` (main after #276), slot6 target dir |
| Server | `axl serve` on `127.0.0.1:7499`, loopback, so no sign-in |
| Data | A copy of `/Volumes/ReyemTech/tmp/axl-perf/axl.db` (the original was not touched): 5 projects, 40 agents, 400 sessions, 60,000 messages, 6,000 tasks. Top-level tasks by status: open 180, requested 60, planning 60, claimed 120, blocked 120, review 60, delivering 120, done 5,040, cancelled 240. I renamed the 5 projects and the task titles in the copy so screenshots read like real work. It is a heavy seed (240 Needs you cards), so the cost of anything that scales with attention shows clearly. |
| Timing | `curl` ×3 per route (last run reported) with the `Server-Timing` header; Playwright 1.64 (Chromium 156) for load, DOM size and screenshots |
| Screenshots | 12 pages × light/dark × 1440/390 px, captured; the light set and 4 dark ones are committed under [`ui-rework/`](ui-rework/) (WebP) |
| Method | impeccable `audit` (technical) and `critique` (UX), adapted to Operate mode, with file:line evidence |

Not done: no screen reader pass, and no real-device touch testing (the 390 px shots are an
emulated viewport).

## 1. Inventory

### 1.1 Pages, and what each one costs

Each figure is one warm request on loopback. "Store calls" and "server ms" come from
`Server-Timing`. "Load" is Playwright navigation to the `load` event, DOM size is the
element count after load, and bytes are the HTML as sent, uncompressed.

| Page | Route | h1? | HTML bytes | Server ms | Store calls | DOM nodes | Load ms |
|---|---|---|---:|---:|---:|---:|---:|
| Overview | `/ui/` | **no** | 635,413 | 104.7 | 150 | 8,116 | 233 |
| Board | `/ui/board` | **no** | 746,038 | 87.1 | 181 | 9,450 | 149 |
| Needs you | `/ui/needs` | yes | 777,472 | 53.1 | 138 | 9,974 | 128 |
| History | `/ui/history` | yes | 29,944 | 52.6 | 139 | 426 | 67 |
| Usage | `/ui/usage` | yes | 81,572 | 72.6 | 143 | 727 | 70 |
| Metrics | `/ui/metrics` | yes | 44,690 | 70.9 | 1 | 866 | 80 |
| Engine | `/ui/engine` | yes | 10,315 | 8.7 | 6 | 198 | 17 |
| Inbox | `/ui/inbox` | only with a message open | 96,511 | 160.8 | 241 | 1,233 | 188 |
| Projects | `/ui/projects` | yes | 30,470 | 78.9 | 321 | 359 | 78 |
| Tokens | `/ui/tokens` | yes | 4,262 | 60.0 | 143 | 73 | 65 |
| Settings | `/ui/settings` | yes | 58,051 | 58.4 | 138 | 754 | 68 |
| Task | `/ui/tasks/{id}` | yes | 27,385 | 73.8 | 162 | 429 | 92 |
| *fragment* pulse (top bar) | `/ui/pulse` | | 720 | 53.0 | 138 | | |
| *fragment* Needs strip | `/ui/needs-you` | | 619,951 | 51.1 | 137 | | |
| *fragment* overview panel | `/ui/overview/panel` | | 15,082 | 122.3 | 12 | | |
| *fragment* board columns | `/ui/board/columns` | | 113,901 | 32.5 | 43 | | |

How to read it:

- The **top bar is the floor**. Tokens (143 calls) and Settings (138) cost what `/ui/pulse`
  costs (138). Engine and Metrics skip the top bar's counts and are the cheapest pages.
  `pulse_counts` builds the whole Needs list to count it (`src/ui/views.rs:2534-2537`).
  PRs #274/#276 brought the top bar down to 19 calls on their fixture. On a seed with 240
  cards it is still 138, because the cost scales with the number of cards.
- **Bytes are the attention list.** The Needs strip is 620 KB of HTML (240 rows, 540 forms,
  1,260 buttons) and is rendered even while it is collapsed. Overview and Board embed it.
- **There is no compression.** `Content-Length: 746038` for the board, even when the request
  sends `Accept-Encoding: gzip`. Gzipped, that page is 21,913 bytes.

### 1.2 Navigation today

The top bar (`templates/base.html:17-44`) holds the brand, then **11 tabs** (Overview, Board,
Needs you, History, Usage, Metrics, Engine, Inbox, Projects, Tokens, Settings), then the
filter box, the pulse (live / blocked / need you), **Pause wake-ups** and Log out. Under it,
`#delivery-banner` loads with its own request on every page (`base.html:45`).

At **1440 px the bar already wraps to two rows**: Pause wake-ups drops to a second line (see
[overview-desktop-light](ui-rework/overview-desktop-light.webp)). At **390 px it is five
rows** before any content
([board-narrow-light](ui-rework/board-narrow-light.webp)).

Engine and Metrics render the bar **without** counts, without the Needs you tab count and
without Pause wake-ups, because they pass `pulse: None` (`src/ui/engine.rs:234`,
`src/ui/process_metrics.rs:77`) and the pulse region has no `load` trigger
([engine-desktop-light](ui-rework/engine-desktop-light.webp)).

### 1.3 Repeated patterns and how they are made today

Counts come from `grep` over `templates/`.

| Pattern | Hand-rolled in | Evidence of duplication or drift |
|---|---|---|
| **Project picker** | 7 variants. Board select `_board_project_switcher.html:3`; History `history.html:12`; Usage `usage.html:26`; Metrics `process_metrics.html:12`; New task `board.html:50`; Add subtask `task.html:529`; Add project `task.html:483`. Settings uses a *tab strip* instead (`settings.html:8-10`), and Inbox uses a For you / All projects segmented control (`inbox.html:5-8`). | Metrics has no key tooltip and uses `value="all"` where every other picker uses `""`. The board moved from the `.lines` tab strip to a select in `7efca8ed`; Settings still uses `.lines`. At 390 px the board select collapses to a bare chevron (`app.css:1333-1334`, [board-narrow-light](ui-rework/board-narrow-light.webp)). |
| Project pill (`span.project[data-line]`) | 24 copies in 12 templates (9 in `task.html`) | Identical markup each time; no macro |
| CSRF hidden input | 83 copies in 20 templates (24 in `task.html`, 15 in `_need_card.html`) | `connect.html` / `move_grant.html` guard it with `if let Some`; others assume it |
| Action form (`form` + csrf + `back` + one button) | ~60 of 90 `<form>`s | Back URLs are built by hand; 20 use `data-confirm` → `window.confirm` (`static/app.js:472`) |
| State mark (`.aspect` + word) | 56 glyph spans | Each call site pairs the word by hand. The Never Glyph Alone rule is enforced only by review. |
| Chips | 72 `class="chip` spans | `_card.html` writes the **whole chip line twice**: line 24 (compact) and line 37 (detailed) are about 2.3 KB of identical delivery-chip markup each |
| Needs-you actions | 2 parallel if-chains on `n.need.key()` strings: `_needs_you.html:27-108` (row) and `_need_card.html:19-193` (card) | 15 kinds × 2 copies of the same forms |
| Reply composer | 4: `inbox.html:62-85`, `_needs_you.html:62-83`, `_need_card.html:169-184`, task page `task.html:416-427` | Importance `<select>` written out 3 times, priority `<select>` twice |
| Tables | `class="usage-table"` reused on 7 templates (Engine, Metrics, Task) | A Usage-specific class name became the generic table |
| Counters (`dl.counters`) | Overview, Usage, Engine, Metrics | Built for short numbers; Engine puts sentences in them (`_engine_health.html:4-8`) |
| Page head | 11 of 15 pages | Overview, Board, Inbox and Needs do it differently or not at all |
| Empty state | 38 `class="empty"` | Text only; some link a next action (`_overview_panel.html:14`), most do not |
| Disclosure (`details`) as menu, popover or form host | 17 | New task, Key, Snooze, Reply, Decline, Delivery, Wake-ups, Autonomy, Compose |
| Hint / notice | `.hint` is defined twice (`app.css:437` muted text, `app.css:1366` amber box), and so is `.notice` (`:450` warn, `:1442` green) | Every hint, "⌘↵ Cmd+Enter to send" included, renders as an amber warning box ([task-desktop-light](ui-rework/task-desktop-light.webp)) |

Askama macros: **0** (`grep '{% macro'` finds nothing). Includes: 26 partials, each relying
on variables in scope by name (`card`, `n`, `token`, `back`, `p`). `_need_hide.html:1` writes
its contract down in a comment; no other partial does.

### 1.4 What htmx does today

| Use | Where |
|---|---|
| `hx-boost` | **nowhere** |
| `hx-post` / `hx-delete` | **nowhere**: all 90 forms are native posts with a redirect (PRG) |
| `hx-get` refresh on SSE ping | pulse, delivery banner, Needs strip, overview panel, board columns, autonomy chip, every project's autonomy panel, pending enrolments, inbox list, task live section, handoff, engine health |
| `sse-swap` (server pushes HTML) | detailed board cards only (`_card.html:28`) |
| `hx-select` / `hx-select-oob` | task page (`task.html:6`), inbox list, handoff |
| `hx-swap-oob` | Needs you tab count (`_tab_count.html`), board switcher (`_board_project_switcher.html:1`) |
| `hx-push-url` | Show more / Show top N on the board (`_columns.html:37-38`) |
| Polling as well as SSE | `every 30s` / `every 60s` on 8 regions |

The SSE stream (`src/ui/mod.rs:712`) mostly sends **pings**, and each listening region
re-fetches itself. An `overview` ping is sent for nearly any event (`src/ui/views.rs:2610+`).
One event on the Projects page with 5 projects causes: pulse, delivery banner, plus 5
autonomy panels. On the board it causes: pulse, Needs strip (620 KB), autonomy chip, columns.
**Every open tab does this separately**, and each pulse and strip fetch rebuilds Needs.

### 1.5 What a click costs today

| Step | Today |
|---|---|
| Nav link | New document. The server renders the full shell and rebuilds Needs for the count. |
| Assets | `Cache-Control: no-cache` + ETag (`src/ui/mod.rs:693`) means 4 conditional requests (CSS, htmx, SSE ext, app.js) per navigation, all answered 304 |
| Live | `/ui/live` closes and reopens; the banner fetches on `load` |
| A button (ack, approve, snooze) | Native POST → 303 → full page GET of `back` → all of the above, and scroll position and open disclosures are lost |
| Wire | Board 746 KB, Overview 635 KB, Needs 777 KB, uncompressed |
| Measured on loopback | 65–233 ms to `load` (table 1.1), with no network latency. Over a 30 ms RTT, 20 Mbit link, the board alone is about 300 ms of transfer plus 5 round trips. |

## 2. Findings

Severity follows impeccable: P1 is major, P2 minor, P3 polish. No P0: nothing blocks a task
outright. "Theme" refers to the owner's numbered feedback.

### Audit health score

| # | Dimension | Score | Key finding |
|---|---|---:|---|
| 1 | Accessibility | 2 | Overview, Board and Inbox have no h1; `window.confirm` for 20 destructive actions; the shortcut footer is `aria-hidden` |
| 2 | Performance | 1 | No compression; 620 KB attention strip re-fetched per event per tab; the top bar rebuilds Needs on every page |
| 3 | Theming | 3 | Tokens are complete in both themes; drift is in duplicated rules (`.hint`, `.notice`) |
| 4 | Responsive | 2 | Top bar is 5 rows at 390 px; board picker collapses; Settings tab strip clips |
| 5 | Implementation integrity | 2 | Coherent visual language (Block Signalling holds), but no components, so drift is structural |
| | **Total** | **10/20** | **Acceptable: significant work needed** |

The Block Signalling language is the strongest asset here and should not be redesigned: the
glyph + word pairs, project line swatches, labelled buttons, dark top bar and flat tonal depth
all hold up in both themes ([board-desktop-dark](ui-rework/board-desktop-dark.webp)). The
problems are structure, transport and composition, not the look.

### P1

| ID | Finding | Evidence | Theme |
|---|---|---|---|
| P1-1 | **Top bar overflows.** 11 tabs plus filter, pulse, Pause and Log out wrap to 2 rows at 1440 px and 5 rows at 390 px. Daily destinations (Board, Needs you) sit beside admin ones (Tokens, Engine) with equal weight. | `base.html:19-43`; [overview-desktop-light](ui-rework/overview-desktop-light.webp), [board-narrow-light](ui-rework/board-narrow-light.webp) | 1 |
| P1-2 | **Every click is a full reload.** No `hx-boost`; all 90 forms post natively with PRG; each navigation revalidates 4 assets and reconnects SSE; actions lose scroll and open state. | §1.4, §1.5; `src/ui/mod.rs:693` | 3 |
| P1-3 | **The top bar rebuilds the attention list on every page and every event.** `pulse_counts` → `Needs::load` = 138 store calls / ~52 ms on the seed, in every page render and every `/ui/pulse` refetch, per tab. | `src/ui/views.rs:2534-2537`; table 1.1 (Tokens 60 ms vs Engine 8.7 ms) | 3 |
| P1-4 | **No HTTP compression.** 746 KB board, 22 KB gzipped (34×). Fine on loopback, painful once hosted. | `curl -H 'Accept-Encoding: gzip'` → no `content-encoding` | 3 |
| P1-5 | **The collapsed Needs strip ships everything.** 240 rows, 540 forms and 1,260 buttons are rendered closed and re-fetched in full (620 KB) on every `overview` ping. This drives the DOM to 8–10k nodes on Overview, Board and Needs. | `_needs_you.html:1-125`; table 1.1 | 2, 3 |
| P1-6 | **Overview does not answer the owner's questions.** It has 5 counters (one reads "Unread for you 30000") and a 24 h agent table where every row on the seed is "stale · No task · last activity 193d ago". Nothing about what is stuck, which project is unhealthy, what shipped, or what to do next. | `_overview_panel.html`; [overview-desktop-light](ui-rework/overview-desktop-light.webp) | 2 |
| P1-7 | **Settings is a flat wall of 36 forms.** 36 rows, each its own `<form>` with its own Save button; no grouping (`ui`, `work`, `review`, `delivery`, `handoff`, `needs_you`, `done` exist only as key prefixes); no search; changes "take effect on the next page load"; overrides are invisible from the defaults tab. | `settings.html:13-68`; [settings-desktop-light](ui-rework/settings-desktop-light.webp) | 6 |
| P1-8 | **The project switcher is not a component, so it drifted.** 7 pickers plus a tab strip. Settings still uses the pre-`7efca8ed` `.lines` tab strip, which grows with every project and clips at 390 px. Metrics' picker differs (`value="all"`, no key). Overview, Needs and Inbox cannot be scoped at all. | §1.3 row 1; [settings-narrow-dark](ui-rework/settings-narrow-dark.webp) | 6, 7 |
| P1-9 | **No component layer.** 0 macros, 26 implicit-contract includes, duplicated chip line, two 15-branch Needs action chains, 4 reply composers. Changes land in one copy and miss the others. | §1.3 | 7 |
| P1-10 | **The shell is assembled per page,** so it is inconsistent. Each page struct re-declares `csrf`, `logout`, `notice`, `pulse` and `nav`; Engine and Metrics drop the pulse and with it the counts and Pause wake-ups. | `src/ui/engine.rs:136,234`; `src/ui/process_metrics.rs:21,77`; `engine.html:3` | 7 |

### P2

| ID | Finding | Evidence | Theme |
|---|---|---|---|
| P2-1 | **Projects: a row of disclosures.** An always-open rename field, plus Delivery, Wake-ups and Autonomy `<details>`. Delivery alone hides 4 forms (stages, sources, webhook create/rotate/delete) and two logs. The "Delivery" summary says nothing about state, while the other two do. Each autonomy panel refreshes itself every 30 s and per event. | `projects.html:36-124`; [projects-desktop-light](ui-rework/projects-desktop-light.webp) | 5 |
| P2-2 | **Inbox, History and Needs overlap, and two names clash.** Inbox "For you" duplicates Needs you's Reply cards. "History" names both the finished-tasks page and the task page's event log (`task.html:395`). History shows only `done` (not cancelled) with a bare "acked" column: no owner, PR or outcome. | `inbox.html`, `history.html`, `_need_card.html:169-193`; [history-desktop-light](ui-rework/history-desktop-light.webp) | 4 |
| P2-3 | **Task page: the thread is the 10th section.** It sits below Blocked, Plan, Lease, Evidence, Delivery, Subtasks, Paths, Dependencies, Related and Delegations. The sidebar holds 9 panels with 8 forms always open; below 820 px all of it stacks under the main column. | `task.html:373`, `413-546`; [task-desktop-light](ui-rework/task-desktop-light.webp) | 8 |
| P2-4 | **Live update fan-out.** One `overview` ping triggers 3–8 independent GETs per tab, several rebuilding Needs. Polling (`every 30s`/`60s`) runs on top of SSE on 8 regions. | §1.4 | 3 |
| P2-5 | **Needs you page: 777 KB, a grid of 240 full cards.** No per-group cap, no compact mode, and a repeated peer-frame sentence on every card. | [needs-desktop-light](ui-rework/needs-desktop-light.webp) | 8 |
| P2-6 | **CSS drift from duplicate rules.** `.hint` (`app.css:437` vs `1366`) turns help text into amber warning boxes. `.notice` (`450` vs `1442`) makes the session-refresh notice green, while DESIGN.md says warn. | `static/app.css` | 7 |
| P2-7 | **Native `confirm()` for destructive acts.** 20 `data-confirm` forms go through `window.confirm` (`app.js:472`): unstyled, no context beyond one sentence, blocks the page. | `grep data-confirm` | 8 |
| P2-8 | **Missing page headings.** Overview, Board, and Inbox with no message open have no h1; the Needs strip's `summary` holds an h2. | §1.1 | 8 |
| P2-9 | **One SSE stream per tab on HTTP/1.1.** Browsers allow 6 connections per host. A second-screen owner with several Axle tabs can queue their own requests behind long-lived streams. | `src/ui/mod.rs:712`; plain-HTTP loopback is h1 | 3 |
| P2-10 | **Board bar on phone.** The project select is a chevron with no visible name; Priority sits on its own row; New task is a `details` popover over the columns. | `app.css:1327-1340`; [board-narrow-light](ui-rework/board-narrow-light.webp) | 6 |

### P3

| ID | Finding | Evidence |
|---|---|---|
| P3-1 | **Pause wake-ups** is a bare link: a global kill switch with no state in the bar until it is on, and no confirm | `base.html:36-39` |
| P3-2 | Redundant **Go** buttons beside auto-submitting selects (board, History "Show") | `_board_project_switcher.html:8`; `app.js:14-17` |
| P3-3 | The shortcut footer is `aria-hidden`; there is no `?` help and no go-to shortcuts | `base.html:50` |
| P3-4 | The delivering glyph uses `box-shadow` for its outer ring, against the Flat Always rule (undocumented exception) | `app.css:219` |
| P3-5 | A Metrics review-round link to github.com lacks the `rel="noopener noreferrer" target="_blank"` every other external link has | `process_metrics.html:76` |
| P3-6 | Counter copy: "Unread for you 30000" does not say where to read them; "Hosts online 0" next to 40 agents shown below | `_overview_panel.html:2-6` |
| P3-7 | Engine and Metrics plumb the theme through a `{% block theme %}` override instead of the shell | `engine.html:3`, `process_metrics.html:3` |

### Mapping to the owner's themes

| Theme | Findings | Answer in |
|---|---|---|
| 1. Navbar crowded | P1-1, P3-1 | C |
| 2. Overview unusable | P1-6, P1-5 | D.1 |
| 3. Slow clicks; websockets, Livewire, SPA? | P1-2, P1-3, P1-4, P2-4, P2-9 | A |
| 4. History + Inbox | P2-2 | D.2, F2 |
| 5. Projects collapsibles → modals? | P2-1 | D.3, F3 |
| 6. Settings, switcher not a component | P1-7, P1-8, P2-10 | B, D.4 |
| 7. Componentise everything | P1-9, P1-10, P2-6 | B |
| 8. Everything else | P2-3, P2-5, P2-7, P2-8, P3-* | D.5–D.7, project-wide |

## A. Interaction model

### A.1 Options compared

| | **htmx done properly** | **WebSockets** | **Livewire-style server components (Rust)** | **SPA (React/Preact)** |
|---|---|---|---|---|
| What changes | `hx-boost` site-wide; content-only renders on `HX-Request`; `hx-post` for act-in-place buttons; preload extension; top bar by OOB swap; SSE pushes HTML once per event | Replace SSE with a bidirectional socket | Stateful components on the server; the client sends events; the server diffs and patches | JSON API for every view, client rendering, client router |
| Fits no-build + strict CSP | Yes (htmx 2.0.4 already vendored; preload is one more vendored file, `script-src 'self'`) | Yes | No mature Rust crate; we would write the protocol. The nearest off-the-shelf "server components over SSE" library (Datastar) evaluates attribute expressions at runtime, which a CSP without `unsafe-eval` blocks: likely a conflict (check its current docs before choosing it) | Needs a bundler or a hand-maintained ESM tree; CSP is fine, no-build is not |
| What the server does | Same askama templates, same handlers; add a `HX-Request` branch and an OOB helper | Same as SSE plus a client→server channel we do not need: actions are ordinary POSTs with CSRF | New component runtime, per-connection state, reconnection, diffing | Second rendering stack; every template rewritten as JSX |
| Duplicates the SaaS front end | No | No | No | **Yes**: a second React UI for the same product |
| Click latency | Content-only render, compressed, no asset or SSE churn: **≤ 60 ms loopback, ≤ 150 ms remote** | Same as htmx for navigation; WS does not speed up a click | Similar to htmx after a large build | Fast after the first load; first load and every data fetch still pay the same store cost |
| Risk | Low: incremental, page by page, no-JS fallback kept | Low value: SSE already carries server→client, and HTTP/2 removes SSE's connection limit | High: an in-house framework | High: rewrite, duplicate, build pipeline |

**Why not WebSockets.** Nothing in the UI needs client→server streaming: actions are rare,
discrete POSTs that already carry CSRF. SSE has auto-reconnect, works through proxies, and
htmx's SSE extension already swaps fragments. WS would add an auth/CSRF handshake and a
second transport to keep in step with `/v1/events`. The one real SSE problem, the 6-connection
limit per host on HTTP/1.1 (P2-9), goes away with HTTP/2 when hosted behind TLS. Locally, one
stream per tab is fine once navigation stops reopening it.

**Why not an SPA.** It conflicts with the no-build principle and would rebuild, in a second
React app, what the hosted SaaS front end is building. The slowness it would hide is mostly
server work (P1-3) and wire size (P1-4), which an SPA's data fetches would pay as well.

### A.2 Recommendation: htmx done properly

1. **Boosted navigation with content-only renders.**
   - `<body hx-boost="true" hx-target="#main" hx-swap="outerHTML show:window:top">` on the
     shell; links and GET forms inherit it.
   - Handlers render either the full page or, when `HX-Request` is set and
     `HX-History-Restore-Request` is not, only `<main id="main">`, plus `<title>` and an OOB
     `<nav>` that marks the current item.
   - askama 0.16 can render a single block of a template (`block = "content"` on the derive),
     so each page keeps one template. A shared `render(page, &headers)` helper in
     `src/ui/components/shell.rs` picks the full or content-only render.
   - Content-only renders **skip the pulse entirely**. Measured proxy: History's content costs
     about 1 store call, against 139 with the shell.
2. **Act in place.**
   - Buttons that change one item (Ack, Approve plan, Approve request, Snooze, Dismiss, Archive,
     quick reply, Set priority, Turn autonomy off) become `hx-post` with
     `hx-target="closest [data-item]"`.
   - The handler returns the updated item, or an empty `200` plus OOB count updates. Native
     posts keep working without JS.
   - `back=` survives only for the no-JS path.
3. **The top bar is pushed, not pulled.**
   - On an event, the server computes the pulse once (debounced 300 ms, one computation for
     all subscribers), renders `_pulse.html`, and sends it as an SSE event `pulse` that the bar
     swaps with `sse-swap="pulse"`.
   - `/ui/pulse` stays only for the first paint and reconnects.
   - The count needs a count-only query (`Needs::count`), not `Needs::load`.
4. **Region pushes replace ping-then-refetch** where the HTML does not depend on the viewer's
   URL: pulse, Needs summary, delivery banner, autonomy chip and card swaps (already done).
   Regions that do depend on it (board columns with filters, inbox list) keep the ping and
   refetch, but one region per page, with all its pieces returned by OOB in that single
   response.
5. **Preload.**
   - Vendor `htmx-ext-preload` and record it in `static/vendor.json`, like the others.
   - Use `preload="mousedown"` on nav and task links. A mousedown-to-click gap of about 80 ms
     hides most of a content-only render.
6. **Make the transport cheap.**
   - Add tower-http's `CompressionLayer` (gzip and br) on `/ui` and `/v1`. This adds
    `tower-http` as a dependency; the crate does not use it today.
   - Serve assets at content-hashed paths (`/ui/static/app.<hash>.css`) with
     `Cache-Control: public, max-age=31536000, immutable`: zero asset requests per navigation.
   - Delete the `every 30s` polls once pushes cover the region; keep one 60 s safety refetch
     per page.
7. **Lazy heavy regions.**
   - The Needs strip renders its summary line only; the rows load on open
     (`hx-trigger="toggle once"`, like the board's subtask list already does).
   - The Needs page caps each group at 12 with "Show all 60".

**Expected latency** (loopback, the same seed; targets for the acceptance criteria in E):

| Interaction | Today | After |
|---|---|---|
| Nav to Board | 149 ms to `load`; 746 KB; 5 requests + SSE reconnect | ~35–45 ms server (columns render 32.5 ms today) + swap; ~25 KB gzipped; 1 request |
| Nav to Settings | 68 ms; 58 KB | < 15 ms server; < 8 KB |
| Ack a done card | POST → 303 → full board reload (~150 ms, 746 KB, scroll lost) | `hx-post`, one card fragment + OOB counts: < 20 ms, < 2 KB |
| One live event, board open | pulse 53 ms + strip 51 ms/620 KB + chip + columns, per tab | One push of pulse and summary computed once for all tabs, + 1 columns refetch per tab |
| Over a 30 ms RTT network | ~300 ms+ transfer for the board alone | ≤ 150 ms per click, about 0 perceived with preload |

## B. Component system

### B.1 Principle

Every repeated pattern in table 1.3 becomes exactly one component. Pages compose components
and do not write the markup themselves, and a test fails a page that does (B.5). Components
are the only place DESIGN.md's named rules are implemented, so a rule is enforced once.

### B.2 Two kinds of component

| Kind | Use for | Mechanism |
|---|---|---|
| **Macro** (askama `{% macro %}`, imported with `{% import "components/ui.html" as ui %}` and called with `{% call ui::pill(p) %}`) | Stateless atoms with a few arguments: pill, chip, state mark, csrf, time, short id, button, empty state | One file per family under `templates/components/`; askama 0.16 has named/default args and `caller()` blocks for wrappers (panel, field row) |
| **Typed component** (a Rust struct with `#[derive(Template)]` and `#[template(path = "components/<name>.html")]`, rendered into a page with `{{ comp\|safe }}`) | Anything with data loading or logic: picker, filter bar, table, task card, need item, modal, top bar, shell | One struct per component in `src/ui/components/<name>.rs`, built by a constructor that takes domain types, so pages cannot pass the wrong shape |

Includes with implicit variable contracts (`{% include "_card.html" %}` relying on `card` being
in scope) go away. Each becomes a typed component or a macro with explicit arguments.

### B.3 Library

File layout:

```
templates/
  components/
    ui.html            atoms: pill, chip, state, presence, priority_chip, short_id, time_ago, csrf,
                       button, link_button, icon-free kbd, empty, loading, error_line
    forms.html         field_row (label + control + hint + error), select, textarea, check,
                       action_form (csrf + back + one labelled button), confirm_form
    layout.html        page_head, section (label head + count + caller), panel, toolbar
    shell.html         (typed) Shell: <html>, head, top bar, banner, <main id="main">, toasts
    topbar.html        (typed) TopBar: brand, primary nav, More menu, scope picker, pulse
    project_picker.html(typed) ProjectPicker
    agent_picker.html  (typed) AgentPicker
    filter_bar.html    (typed) FilterBar: picker(s), segmented, search, density; GET form
    segmented.html     (typed) Segmented: labelled link group with aria-current
    table.html         (typed) DataTable: caption, sticky head, num columns, empty row, scroll
    list.html          (typed) RowList: card-filled list with 1px dividers, data-nav rows
    task_card.html     (typed) TaskCard { density: Detailed|Compact|Row }
    chip_line.html     (typed) DeliveryChips: the PR/CI/merged/release/deploy chips, once
    need_item.html     (typed) NeedItem { layout: Row|Card }: one action table per kind
    stage_badge.html   (typed) StageBadge / StageRows
    counters.html      (typed) Counters: numeric KPIs only
    modal.html         (typed) Dialog { kind: Confirm|Form|Drawer } on native <dialog>
    composer.html      (typed) Composer: reply/post box with quick replies + importance
    settings_row.html  (typed) SettingRow / SettingsSection
    toast.html         flash + toast region (aria-live)
    gallery.html       every component in every state (dev only, B.6)
src/ui/components/
  mod.rs  shell.rs  topbar.rs  project_picker.rs  agent_picker.rs  filter_bar.rs  table.rs
  task_card.rs  need_item.rs  modal.rs  composer.rs  settings_row.rs  render.rs (full vs HX)
```

Naming:

- Templates are named for what they are (`project_picker`, never `board_switcher`).
- Macros are short verbs or nouns (`ui::pill`, `ui::state`, `forms::action_form`).
- CSS classes use the component name as a prefix (`.picker`, `.picker-option`), and
  `data-variant` carries the variants. That replaces page-named classes such as
  `.usage-table` and `.board-project-switcher`.

| Component | Replaces (today) | Contract | DESIGN.md tokens / rules |
|---|---|---|---|
| **Shell** | per-page `csrf/logout/notice/pulse/nav` fields in ~20 page structs; `{% block theme %}` overrides | `Shell::new(&state, &session, Nav::Board).await` loads pulse, theme, csrf **once**; full vs content-only render | `bar`, `bar-*`, `ground`; Tabular rule on body |
| **TopBar** | `base.html:17-44` | primary items, More groups, scope picker, pulse, wake-ups state | Navigation section; Never Glyph Alone (pulse items carry words) |
| **ProjectPicker** | 7 selects + Settings tab strip + Inbox segmented | `ProjectPicker { name, options: Vec<ProjectOption>, selected, allow_all, label, autosubmit }` → labelled native `<select>` with the line swatch beside it (a select cannot colour options) and the key as the tooltip; the same value for "all" everywhere (`""`) | Line Is Identity; `line-*`; input tokens |
| **AgentPicker** | Usage agent/host/harness selects, compose "To" | same shape; mono for ids | Mono Means Machine |
| **FilterBar** | `history-bar`, `inbox-bar`, `usage-filters`, `board-bar` + `priority-filter`, engine filters | GET form; pickers + segmented + search; autosubmits with JS, Apply button without | spacing sm/md; `label` type for field labels |
| **Segmented** | `nav.segmented` ×6 | links with `aria-current`; no Go | `card`, `rule-strong`, ink selected |
| **DataTable** | `usage-table` ×7 | `columns: Vec<Col { label, num, mono }>`, rows of cells, empty text, caption | `card`, `rule`; Tabular rule |
| **RowList** | `ul.rows`, `ul.agents`, `msg-list`, `child-list`, `need-rows` | `data-nav` rows for j/k; dividers | Counters and lists section |
| **TaskCard** | `_card.html` (both densities), history row, child row, overlap row, dependency row | `TaskCard::detailed/compact/row(task_view)`; chips via `DeliveryChips` once | Cards section; Shape Carries State |
| **DeliveryChips** | duplicated chip line `_card.html:24` and `:37` | one render | chip tones `ok/warn/danger` |
| **StateMark / StageBadge** | 56 `.aspect` spans + hand-paired words | `ui::state(aspect, word)` emits glyph **and** word; there is no API for a glyph alone | Never Glyph Or Colour Alone; Signal Is State |
| **NeedItem** | `_needs_you.html:15-112`, `_need_card.html` | one `NeedKind → actions` table in Rust (`fn actions(kind) -> Vec<Action>`); row and card layouts render the same action list | Needs you section; amber band tokens |
| **Composer** | 4 reply boxes, 3 importance selects | `Composer { target, quick_replies, importance: bool, label, submit }` | input tokens; Cmd+Enter hint as muted text |
| **Dialog** | `window.confirm` ×20; New task `details`; future Projects forms | native `<dialog>` opened by `[data-dialog]`; `Confirm` (title, consequence sentence, verb button), `Form`, `Drawer` (right sheet, 420 px, full width on phone); focus returns to the opener; Esc closes | Flat Always (1px border, no shadow); danger button |
| **SettingRow / SettingsSection** | `settings.html:15-66` | label, key (mono), one-line help + "More", value control, source badge, overridden-in list, reset | `label`, `muted`, `warn` for overridden |
| **PageHead** | 11 hand-written `.page-head` blocks | h1 + one-sentence lede + optional actions slot | `page-title-list` |
| **Empty / Loading / Error** | 38 `.empty`, 1 `.loading`, `.error` lines | `ui::empty(text, action?)`; every empty state names the next action where one exists | `muted`; error bar |
| **Toast / Flash** | `.notice` (two definitions) | one `#toasts` region (`aria-live=polite`); server sets `HX-Trigger: {"toast": …}` or a flash cookie for no-JS | `warn-soft` for notice, `ok` for done; one definition |

### B.4 Testing each component

- **New test module `tests/ui/components.rs`.** It renders each component struct and macro
  from fixtures, with no server, and asserts on the HTML.
  - **State marks:** every `.aspect` is followed by a non-empty text sibling. This enforces
    the Never Glyph Alone rule mechanically.
  - **Labels:** every control has a `<label>` or `aria-label`; every `<button>` has text.
  - **Picker:** "All projects" value is `""`, the selected option round-trips, and every
    option has a key title.
  - **Dialog:** a Confirm names its consequence, and a danger variant uses `.danger`.
  - **Action forms:** an `action_form` always carries the CSRF field.
- **Expected-HTML files** (`tests/ui/components/*.html`) for each component's fixtures, or
  `insta` if it is added as a dev-dependency. They change only on purpose, which makes drift
  a visible diff.
- **Page tests** in `tests/ui/<area>.rs` assert the composition: the page uses the component
  (`data-component="project-picker"` marker attribute) rather than its markup.

### B.5 The rule, enforced by a test (a ratchet)

Add `tests/ui_templates_lint.rs`. It reads every `templates/*.html` outside
`templates/components/` and fails on raw markup that has a component:

| Forbidden outside `components/` | Use instead |
|---|---|
| `name="csrf"` | `forms::action_form` / `forms::csrf` |
| `class="project"` with `data-line` | `ui::pill` |
| `class="aspect"` | `ui::state` / `StageBadge` |
| `class="chip` | `ui::chip` / `DeliveryChips` |
| `<select` whose options include "All projects" | `ProjectPicker` |
| `data-confirm` | `Dialog::Confirm` |
| `<table` | `DataTable` |
| `class="page-head"` | `layout::page_head` |
| `class="empty"` | `ui::empty` |

- It is a **ratchet**: `templates/components/lint-baseline.txt` lists today's counts per file.
  The test fails if any count rises, and prints the new lower numbers when one falls, so each
  migration PR lowers the baseline in the same commit. The final phase deletes the baseline
  file, and the rule becomes absolute.
- **CSS twin:** a test fails if any selector is defined at top level twice in
  `static/app.css`, which would have caught `.hint` and `.notice`.

### B.6 Component gallery

`/ui/components` is served only when the server runs with `AXL_UI_GALLERY=1`. It renders
`gallery.html`: every component in every state, in both themes side by side
(`data-theme` per half). It is the visual review surface for PRs, and the screenshot script
(project-wide section) captures it.

## C. Navigation and information architecture

### C.1 Grouping

| Group | Items | Why |
|---|---|---|
| **Primary** (always visible) | **Home** (was Overview), **Needs you** + count, **Board**, **Activity** (Inbox + History, D.2) | What the owner does all day: glance, decide, watch work, look back |
| **More ▾ · Insights** | Usage, Metrics, Engine | Read-mostly analysis, weekly not hourly |
| **More ▾ · Admin** | Projects, Tokens, Settings, Approve a code (connect/move-grant) | Configuration |
| **System status** (right side) | live · blocked · need you counts; **Wake-ups: on/paused** toggle with confirm; autonomy held | State, not destinations; each count links to its filtered view |
| **Global** | Project scope picker; ⌘K palette; account (Log out) | Apply to every page |

That is 11 tabs down to 4 primary items plus a menu.

### C.2 Desktop wireframe (1440 px, one 44 px row)

```
┌──────────────────────────────────────────────────────────────────────────────────────────────────────┐
│ ━■━ axle │ ▾ All projects │ Home  Needs you 12  Board  Activity  More ▾ │ ⌘K Search or jump… │ ◐ 3 live  ■ 2 blocked  ◎ 12 need you  Wake-ups: on ▾ │
└──────────────────────────────────────────────────────────────────────────────────────────────────────┘
 Delivery paused: GitHub token rejected since 10:02 — delivery stages are paused.            (banner, only when true)

 More ▾
 ┌──────────────────────────┐
 │ INSIGHTS                 │
 │   Usage                  │
 │   Metrics                │
 │   Engine                 │
 │ ADMIN                    │
 │   Projects               │
 │   Tokens                 │
 │   Settings               │
 │   Approve a code         │
 │ ──────────────────────── │
 │   Log out                │
 └──────────────────────────┘
```

- The current page is marked by `aria-current` and the 2px underline. When it is under More,
  the More button reads "More: Settings ▾", so the location is never hidden.
- **Wake-ups: on ▾** opens a small menu with "Pause wake-ups…", which goes through a confirm
  Dialog. Paused, it reads **Wake-ups paused** in warn, with the blocked glyph and the word.
- The scope picker sets the scope for every page (C.4).

### C.3 Phone wireframe (390 px, two rows)

```
┌──────────────────────────────────────┐
│ ━■━ axle   ▾ All projects    ⌘K  ☰   │   ☰ opens a sheet: primary items, More groups, Log out
├──────────────────────────────────────┤
│ Home  Needs 12  Board  Activity      │   scrolls sideways if needed; counts in words
│ ◐ 3 live · ■ 2 blocked · ◎ 12 need you│
└──────────────────────────────────────┘
```

The "☰" button is labelled "Menu" for assistive tech and shows the word "Menu" beside the
glyph, per the "text on every glyph" rule.

### C.4 Global project scope

- **One `ProjectPicker` in the top bar.** Choosing a project sets `?project=<id>` on the
  current page and remembers it in a cookie (`axl_scope`). Every page reads the scope: Home,
  Needs you, Board, Activity, Usage, Metrics, Settings (as the edit scope), Projects (opens
  that project).
- A page-level filter can still widen to "All projects" for that view; the URL carries it.
- This replaces the board's switcher, History's and Usage's selects, and Settings' tab strip.
  Forms that pick a project for an action (New task, Add subtask, Add project) use the same
  component with `autosubmit: false`.

### C.5 Command palette (⌘K / Ctrl+K)

- A `Dialog` with a search field. `hx-get="/ui/search?q=…"` fires on
  `input changed delay:120ms`, and the server returns grouped results:
  - Pages
  - Tasks, by short id `axl-…` or title
  - Projects
  - Agents
  - Settings keys, jumping to the row
  - Actions: "Pause wake-ups", "New task", "Approve code"
- Arrow keys move, Enter opens. No client index, no external script; it fits the CSP.
- Go-to shortcuts: `g h` Home, `g n` Needs you, `g b` Board, `g a` Activity, `g s` Settings.
  `?` opens a keyboard help Dialog, which replaces the `aria-hidden` footer.
- The current "Filter this page /" box stays as the page filter. It moves out of the top bar
  into each page's FilterBar, where it sits beside the other filters it combines with.

## D. Page redesigns

Wireframes use DESIGN.md's vocabulary: `○` open, `◐` claimed, `■` blocked, `◎` review,
`●` done or live, each always followed by its word. They show layout and hierarchy, not final
copy.

### D.1 Home (was Overview): attention-first dashboard

Questions it answers, in order:

1. Is anything waiting on me?
2. Is anything stuck or broken that is not on me?
3. Which project is healthy, and which is not?
4. Who is working on what, right now?
5. What just finished or shipped?

```
 Home                                                           scope: All projects   updated live
 ┌ NEEDS YOU · 12 ──────────────────────────────────────────┐ ┌ STUCK · 5 ───────────────────────────────┐
 │ ◎ Plan       Migrate board to shipping   web-app  2h     │ │ ■ blocked   Handle tmux errors  billing  │
 │              [Approve plan] [Open]                       │ │             waiting on: CI · 3h          │
 │ ◌ Request    Rotate App key ← web-app    axle     40m    │ │ ⚠ CI failing  PR #96  web-app  6h        │
 │              [Approve request] [Decline…]                │ │ ⌛ lease expired  Paginate events  axle   │
 │ ■ Blocked on you  Fix flaky test         axle     15m    │ │ ⌛ stalled 45m  Dark theme pass  docs     │
 │              [Reply…]                                    │ │ [Open Board filtered to stuck →]         │
 │ … 9 more   [Open Needs you →]                            │ └──────────────────────────────────────────┘
 └──────────────────────────────────────────────────────────┘
 PROJECTS
 ┌──────────────────────────────────────────────────────────────────────────────────────────────────────┐
 │ ━ web-app        ○ 4 open  ◐ 3 claimed  ■ 1 blocked  ◎ 2 review  ⊙ 2 shipping │ 2 live │ Autonomy: pick up │ Delivery ok   │
 │ ━ axle           ○ 9 open  ◐ 1 claimed  ■ 0 blocked  ◎ 0 review  ⊙ 1 shipping │ 1 live │ Autonomy held: week 81% │ ok  │
 │ ━ billing-api    ○ 2 open  ◐ 0 claimed  ■ 2 blocked  ◎ 1 review  ⊙ 0 shipping │ 0 live │ Autonomy: off │ Delivery paused │
 └──────────────────────────────────────────────────────────────────────────────────────────────────────┘
   each count is a link to the Board filtered to that project and column; the row is the project's line
 AGENTS · 3 live of 40 seen today                                                  [Show 37 stale]
 ┌──────────────────────────────────────────────────────────────────────────────────────────────────────┐
 │ ● live  claude-code@mbp   ━ web-app   Migrate board to shipping  · Bash 12s ago  Context 41%  [Hand off]│
 │ ● live  codex@studio      ━ axle      Split store by area        · Edit 40s ago  Context 72% · high      │
 │ ● live  opencode@nuc      ━ docs      No task (idle 6m)                                                 │
 └──────────────────────────────────────────────────────────────────────────────────────────────────────┘
 RECENT · last 2 hours                                                              [Open Activity →]
   ● done      Fix flaky lease test       axle      by codex@studio      12m ago   PR #312 merged
   ⊙ released  v0.1.15                    axle      3 tasks              40m ago
   ◐ claimed   Dark theme contrast pass   docs      by claude@mbp        1h ago
```

- **Not a table and not "cards everywhere".** It is four labelled panels of dense lists on the
  ground, one level deep, as DESIGN.md asks.
- **Needs you shows its top 5** with the same `NeedItem` row component and one primary action
  each. The full list lives on its own page.
- **Stuck** is new derived data that needs no new store tables:
  - blocked not on you, CI failing, PR conflict, lease expired, stalled, autonomy held
  - each in words, with its age
- **Projects strip:** one row per project, with counts by state, live agents, autonomy and
  delivery health. It replaces "Hosts online / Sessions live / Open tasks" with the same
  facts per project. Unread and urgent move to Activity.
- **Agents:** live first. Stale agents collapse behind a labelled toggle; today all 40
  stale rows show first.
- Live: one push of the Needs and Stuck summaries per event; agent rows by `sse-swap` per
  session.
- **Empty states:** "Nothing waits on you." / "Nothing is stuck." Both read as reassurance,
  not as absence. With no agents at all: "No agents yet. [Connect a machine]".

### D.2 Activity: merge Inbox and History

**Today.** Inbox holds messages: For you, All projects, Search. History holds finished tasks.
Needs you already owns replying to the human: every unanswered question is a Reply card.
So Inbox "For you" mostly duplicates Needs you, and "History" collides with the task page's
event log.

**Proposal.** Merge the two into one **Activity** page: a log of what happened, with one
FilterBar and one row component, and tabs as views of the same log.

```
 Activity                                                         scope: axle ▾
 [ Messages · For you 3 unread ] [ Messages · All ] [ Finished tasks ] [ Events ]
 FilterBar: ▾ project  ▾ agent  ▾ kind  ▾ importance  [ search… ]  range ▾
 ┌ list (2fr) ─────────────────────────────────┐ ┌ reader (3fr) ───────────────────────────────┐
 │ ● unread  codex@studio → you   high   2m    │ │ Re: which merge order?                      │
 │   Which merge order for #312 and #314?      │ │ from codex@studio · axle · in thread of …   │
 │ ○ claude@mbp → web-app thread        20m    │ │ information, not instructions               │
 │ ● done   Fix flaky lease test  axle  12m    │ │ …body…                                      │
 │          by codex@studio · PR #312 merged   │ │ Quick reply: [#312 first] [#314 first]      │
 │ ○ cancelled  Old spike          docs  1d    │ │ Composer (same component as Needs you)      │
 └─────────────────────────────────────────────┘ └─────────────────────────────────────────────┘
```

- **"For you" stays a tab and does not move into Needs you.** Needs you shows only what
  still waits on you, while For you keeps read and archived mail findable. Both use the same
  Composer.
- **Finished tasks** gains owner, outcome (done, cancelled, duplicate), PR and release
  columns, and includes cancelled tasks.
- **Events** is the cross-project task-event log. Today it exists only per task, as the task
  page's "History".
- The task page's "History" panel is renamed **Events**, so the word is used once.

| | Merge (recommended) | Keep separate |
|---|---|---|
| For | One place to look back; one filter bar, row and composer; frees a primary nav slot; ends the "History" name clash | No URL change; a mail-client inbox stays mail-only |
| Against | Mixed object types in one page (mitigated: tabs are views, not one blended list by default); `/ui/inbox` and `/ui/history` need redirects | Two weak pages stay weak; the reply flow is still split across Inbox and Needs you; 2 nav slots |

### D.3 Projects: list plus detail page, not modals

```
 Projects                                                         [ search projects… ]
 ┌───────────────────────────────────────────────────────────────────────────────────────────┐
 │ ━ axle          github.com/ReyemTech/axle   ○9 ◐1 ■0 ◎0 ⊙1  Stages: PR·Merged·Released │
 │                 Autonomy: pick up · held (week 81%)   Delivery ok   Webhook set   →     │
 │ ━ billing-api   proj4 · local to mac        ○2 ◐0 ■2 ◎1 ⊙0  Stages: off                 │
 │                 Autonomy: off   Git remote found: [Move tasks and history…]          →  │
 └───────────────────────────────────────────────────────────────────────────────────────────┘

 /ui/projects/{id}
 ━ axle   github.com/ReyemTech/axle    [Rename…]  [Open board]  [Settings for axle]
 ┌ On this page ┐ ┌──────────────────────────────────────────────────────────────────────┐
 │ Summary      │ │ DELIVERY  Stages after a PR: ☑ In PR ☑ Merged ☑ Released ☐ Deployed │
 │ Delivery     │ │           Release source ▾  Tag prefix [v*]  Deploy source ▾  Env [production] │
 │ Webhook      │ │           [Save delivery]                                         │
 │ Autonomy     │ │ WEBHOOK   URL … fingerprint ab12 set 3d ago  [Rotate…] [Delete…]   │
 │ Wake-ups     │ │ RECENT SIGNALS  (DataTable)                                       │
 │ Overrides    │ │ AUTONOMY  Mode: pick up [Change…]  Limits … Holding … Nudging …   │
 └──────────────┘ │           [Turn autonomy off…]                                    │
                  │ WAKE-UPS  Auto-start peer requests: Off [Change…]                 │
                  │ OVERRIDES 4 settings differ from your defaults (inline SettingRows)│
                  └──────────────────────────────────────────────────────────────────┘
```

**Recommendation: a detail page, with modals only for short, single-purpose acts.** Rename,
Rotate, Delete and Move-tasks are modals with consequences stated. A detail page fits
better than a modal for the rest:

- **Linkable.** The delivery banner, Settings, the autonomy chip and Needs cards all need to
  link to "this project's delivery" or "this project's autonomy". Today they link to
  `#project-<id>` anchors inside collapsed `<details>`.
- **Live.** Autonomy refreshes in place. A live-refreshing form inside a modal fights the
  user's focus.
- **Room for growth.** Delivery has 4 forms plus 2 logs, which is too much for a modal.
- **Phone friendly,** and needs no focus-trap code beyond the native `<dialog>`.

### D.4 Settings

Questions it answers:

- What is set, and where does each value come from?
- What does this project override?
- Where is the setting for X?

```
 Settings                                    Editing: [ Your defaults ▾ ]  (the ProjectPicker)   [ search settings… ]
 ┌ Sections ──────┐ ┌──────────────────────────────────────────────────────────────────────────────────┐
 │ Interface   5  │ │ WORK & WAKE-UPS                                                                    │
 │ Work & wakes 6 │ │ ─────────────────────────────────────────────────────────────────────────────────── │
 │ Autonomy    7  │ │ Quiet hours          work.quiet_hours                 [22:00-07:00      ] ☐ own mail │
 │ Review      5  │ │   No wake-ups inside the ranges, server time. More…   Your default                │
 │ Delivery    5  │ │                                                       Overridden in: axle, web-app │
 │ Needs you   3  │ │ Wake on new task     work.wake_on_new_task            (● On ○ Off)                 │
 │ Handoff     5  │ │   …                                                   Built-in default             │
 │ Done        1  │ │ Stall minutes        work.stall_minutes               [ 30 ] min                    │
 └────────────────┘ │   …                                                   Overridden for axle: 45 [Reset]│
                    │                                                        Saved ✓ (toast, Undo)        │
                    └──────────────────────────────────────────────────────────────────────────────────┘
```

- **Grouping:** sections come from key prefixes, with autonomy split out of `work.*`. The
  section index is in-page anchors with counts. There are 8 sections for 36 keys.
- **Search:** a client-side filter on label, key and help, the same mechanism as today's page
  filter. "No setting matches 'merge'. Try 'delivery'."
- **One switcher:** "Editing:" is the shared ProjectPicker. Under it, a sentence:
  - Defaults: "Your defaults: projects inherit these unless they override."
  - A project: "Overrides for axle: 4 set here, the rest inherited."
- **Overrides inline:**
  - On the defaults scope, each row lists "Overridden in: axle, web-app" (links).
  - On a project scope, an inherited row shows the inherited value and source; an overridden
    row shows the warn label "Overridden" and Reset.
  - Keys that only make sense as defaults (`ui.default_view`, `ui.theme`, `…_budget_all`)
    read "Your defaults only" with a link, as now.
- **Saving:**
  - Each control saves on change (`hx-post` per row) and shows "Saved" with **Undo** in a
    toast. The settings log is append-only, so Undo is a new write of the previous value.
  - Without JS, each section has one **Save section** button, not one button per row.
  - "Takes effect on the next page load" goes away: a saved setting triggers
    `SettingsChanged` → one push, and the pages that read it re-render.
- **Help** collapses to one line with "More…"; the full sentence stays one click away.

### D.5 Board

```
 Board                                                     scope: All projects (top bar)
 FilterBar: Priority (Any|Urgent|High|Normal|Low) · View (Detailed|Compact) · [filter cards… /]  [Key] [New task]
 ◎ Needs you 12 · 4 plans · 3 requests · 5 stalled  [Open ▸]   (summary only; rows load on open)
 ┌ ○ OPEN 240 ┬ ◐ CLAIMED 120 ┬ ■ BLOCKED 120 ┬ ◎ REVIEW 60 ┬ ⊙ SHIPPING 180 ┬ ● DONE 0 unseen ┐
 │ …unchanged column grammar, TaskCard component…                                       │
```

- **Keep:** the column grammar, the cards, compact density and the Key. They work.
- **Change:**
  - Project scope comes from the top bar; that fixes P2-10.
  - Priority, density and filter share one FilterBar row.
  - **New task** becomes a Drawer Dialog: it no longer covers the columns, and it keeps the
    draft when it closes.
  - **Ack** and **Ack all** become `hx-post` and keep scroll position.
  - Add an h1, visually compact: "Board".

### D.6 Task page

Questions it answers:

1. What state is it in, and who holds it?
2. What is the latest conversation?
3. What do I need to do: approve, unblock or merge?
4. Where is the code: PR, CI, paths?

```
 Subtask of Migrate board ▸                                                             axl-0000005d
 Handle tmux handoff driver errors
 ■ blocked · ━ billing-api · priority: normal · held by claude14@host2 ○ stale · lease does not run while blocked
 [Post…]  [Mark done…]  [Force release…]  Actions ▾ (Set priority · Link task · Move under parent · Add project · Add subtask · Cancel task…)
 ┌ main (thread first) ────────────────────────────────────────┐ ┌ rail ───────────────────────────────┐
 │ ■ BLOCKED ON YOU — answer in the thread  (decision panels   │ │ DELIVERY  In PR ● · Merged ○ · …    │
 │   stay on top when they wait on you: Blocked, Plan)         │ │   PR #96  CI failing  [Merge PR]    │
 │ THREAD                                                      │ │ SUBTASKS 2 of 5 done  ●●◐○○         │
 │   msg … msg … msg                                           │ │ DEPENDENCIES  blocked by axl-1a2b   │
 │   Composer (sticky at the bottom of the thread)             │ │ PATHS 12 · overlaps 1               │
 │ Tabs: Evidence · Paths · Related · Delegations · Events     │ │ USAGE  1.2M tokens · $4.10          │
 └─────────────────────────────────────────────────────────────┘ └─────────────────────────────────────┘
```

- Decision panels (Blocked on you, Plan awaiting you) stay first. After them comes the
  **thread**, today the 10th section, with the Composer at its foot, like a chat.
- Facts that are "state" move to a right rail of compact summaries: Delivery, Subtasks,
  Dependencies, Paths, Usage.
- Rarely used forms (Link a task, Move under parent, Add project, Add subtask, Set priority)
  move behind **Actions ▾**, each opening a Form Dialog. That removes 8 always-open forms.
- Cancel task and Force release use Confirm Dialogs that state the consequence ("claude14 loses
  the claim; the task reopens").
- The lease line goes into the header, in words.

### D.7 Needs you, Engine, Usage, Metrics, Tokens

| Page | Change |
|---|---|
| **Needs you** | Same `NeedItem` card. Each group shows 12, then "Show all 60". A compact/row view toggle (row = today's strip rows). The peer-frame sentence is said once per group head, not per card (P2-5). |
| **Engine** | Moves under More › Insights. Gets the Shell, so it has the pulse and Pause again (P1-10). `DataTable` replaces `usage-table`. Status line as a `facts` list, not counters (counters are for numbers). |
| **Usage** | The 11 filters become a FilterBar with Range, Group by and Billing visible and "More filters ▾" for the rest. Project comes from the global scope. |
| **Metrics** | Uses the shared ProjectPicker and DataTable; fix the external link (P3-5). |
| **Tokens** | Connect a machine becomes a primary action at the top. A token row uses RowList. Scope grant/revoke moves into a Form Dialog per token, so it stops showing an inline form on every row. |
| **Login, Error** | Use the Shell's bare variant; the error page gets "Go back" alongside "Back to the overview". |

## E. Phased rollout

Six PRs, each shippable alone, in this order. Each updates `docs/web-ui.md` for anything a
user would notice. Each PR is `feat(ui)` or `refactor(ui)` as fits. Hot files (`base.html`,
`app.css`, `app.js`, `src/ui/mod.rs`) are touched by every phase, so the phases are
**serialized, not parallel**.

| # | PR | Scope | Acceptance criteria | Tests |
|---|---|---|---|---|
| 1 | **Components foundation and Shell** (`refactor(ui)`) | `templates/components/` (ui, forms, layout macros); `src/ui/components/{shell,topbar,project_picker,table,modal}.rs`; Shell used by every page; Engine/Metrics get the pulse; `.hint`/`.notice` duplicates resolved; gallery at `/ui/components` | Pixel-identical pages except the fixed bugs (Engine/Metrics bar, hint styling); ratchet baseline committed; every page renders through `Shell` | `tests/ui/components.rs` (rendering + Never Glyph Alone + labels); `tests/ui_templates_lint.rs` ratchet; CSS duplicate-selector test; existing UI tests stay green |
| 2 | **Transport** (`perf(ui)`) | `CompressionLayer`; hashed immutable assets; `HX-Request` content-only renders (askama block); `hx-boost` on the Shell; preload ext vendored; pulse computed once and pushed via SSE; `Needs::count`; Needs strip lazy rows; polls removed where pushed | On the audit seed: Board nav ≤ 40 KB gzipped and ≤ 45 ms server; Settings nav ≤ 15 ms; `/ui/pulse` ≤ 20 store calls; 0 asset requests on a boosted nav; one live event = 1 pulse computation regardless of open tabs; every page still works with JS off | `store_matrix!` for `Needs::count`; UI tests for `HX-Request` vs full render and history-restore; live test asserting the `pulse` event payload; a `Server-Timing` budget test on the seed fixture (call counts, not ms) |
| 3 | **Navigation and scope** (`feat(ui)`) | TopBar with 4 primary items + More; Wake-ups toggle with Confirm; global ProjectPicker + `axl_scope` cookie; ⌘K palette + `/ui/search`; `g`-shortcuts + `?` help; h1 on every page | Bar is 1 row at ≥ 1100 px and 2 rows at 390 px; every page honours the scope; palette finds a task by short id, a setting by key; keyboard-only reachability of every nav item | UI tests per page for scope; search endpoint tests (tasks, projects, settings, agents); a11y assertions (one h1, labelled controls) in `tests/ui/components.rs` |
| 4 | **Home and Needs you** (`feat(ui)`) | Home dashboard (Needs top 5, Stuck, Projects strip, Agents, Recent); `NeedItem` component replacing both chains; Needs page caps + view toggle; act-in-place `hx-post` for need actions | Home answers D.1's 5 questions on the seed in one viewport at 1440 px; Needs page ≤ 150 KB gzipped on the seed; approving a plan from Home updates in place without reload | `tests/ui/needs.rs` per kind × layout (one action table); Home tests for Stuck derivation (blocked-not-on-you, CI failing, lease expired, stalled) |
| 5 | **Settings and Projects** (`feat(ui)`) | Settings sections + search + inline overrides + per-row hx-post save + Undo toast; Projects list + `/ui/projects/{id}` detail; Rename/Rotate/Delete/Move as Dialogs; Settings tab strip deleted | All 36 keys reachable by search; an override visible from the defaults scope; deep links from banner/Needs/autonomy chip land on the right project section; no `<details>` left on Projects | `tests/ui/settings.rs` (sections, search markup, overridden-in, save + undo writes the log); `tests/ui/projects.rs` detail page + redirects from `#project-<id>` anchors |
| 6 | **Activity and Task page** (`feat(ui)`) | Activity page (Messages For you / All, Finished tasks, Events) with redirects from `/ui/inbox` and `/ui/history`; task page reorder (thread first, rail, Actions menu, Dialogs); Composer component everywhere; ratchet baseline deleted | Old URLs redirect with their query; finished tasks include cancelled with outcome; task page shows the thread above the fold at 1440 × 900 when nothing waits on you; lint has no baseline left | `tests/ui/history.rs` → Activity; task page tests for the Actions dialogs; lint absolute |

Order rationale:

- Phase 1 makes every later page a composition.
- Phase 2 is before any visual change, so the owner feels the speed first. It also stays
  revertible on its own.
- Phases 3 to 6 each touch one area, and their PRs stack on the previous one with `gh stack`.

## F. Decisions for the owner

| # | Question | Options | Recommendation |
|---|---|---|---|
| F1 | **Interaction model** | **a.** htmx done properly (A.2) · **b.** an SSE "server component" library (Datastar-style; needs a CSP exception) · **c.** SPA (React/Preact) | **a.** It fixes the measured causes (server work, bytes, reloads) without a build step or a second React UI. |
| F2 | **Inbox and History** | **a.** Merge into **Activity** with tabs (D.2) · **b.** Keep both, rename History to "Finished", leave Inbox as mail · **c.** Fold Inbox's For you into Needs you and drop Inbox | **a.** One log, one filter bar, and the "History" clash ends. |
| F3 | **Projects** | **a.** List + detail page, Dialogs only for short acts (D.3) · **b.** Keep one list, move each disclosure into a modal · **c.** Keep as is, add state to the Delivery summary | **a.** Deep links and live panels need a page; modals suit only the short confirm and rename acts. |
| F4 | **Project scope** | **a.** One global scope in the top bar, remembered, overridable per page by URL · **b.** Per page, but the same ProjectPicker component everywhere · **c.** Global, never overridden | **a.** One switcher (theme 6), and the URL still lets a page widen to All. |
| F5 | **Settings saving** | **a.** Save on change per row with an Undo toast; Save section without JS · **b.** One Save per section · **c.** Keep a Save per row | **a.** The fewest clicks, the log makes Undo safe, and no-JS keeps a fallback. |

## Project-wide improvements

These came up during the audit and are outside the UI itself.

- **Compression** belongs on `/v1` too: JSON task and message lists compress just as well as
  the HTML does.
- **Count-only queries for attention.** `Needs::load` is the hot path behind the top bar and
  the strip. A `Needs::count` (or a cached count invalidated by the event bus) also helps
  `whoami` and `/v1`.
- **A realistic demo seed.** The perf DB (`Project 1`, `Task 1`, 30,000 unread) is good for
  load and poor for judging a design. Add `axl dev seed --demo`, which writes a few named
  projects, mixed states, PRs and quick-reply questions. Use it for `docs/images` and for the
  gallery.
- **Screenshot script.** Commit the Playwright capture used here as `scripts/ui-shots.mjs`
  (run by hand, not in CI). It takes every page × light/dark × 1440/390 from the demo seed,
  and lets PRs attach before/after images.
- **`docs/web-ui.md` structure.** At 993 lines, organised by page, it should follow the new
  IA. Each phase edits its section.
- **HTTP/2 in hosted deployments** (Helm ingress) removes the per-tab SSE connection ceiling;
  note it in `docs/deploy/`.
- **Settings registry.** Labels and value wording live in a 100-line `match` in
  `src/ui/settings.rs` (`label_of`, `value_text`). Moving them into the settings spec, next to
  each key's kind and default, keeps the UI, `docs/web-ui.md` and `settings_get` in step.
