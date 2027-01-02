# Web UI

The web UI at `/ui` is the human's control room: who is working, on what, what is stuck, and
what is waiting on you. It is meant to stay open on a second screen and updates live. Its
visual language, "Block Signalling", borrows from railway signals: every state has a signal
glyph, a colour and a text label, so nothing relies on colour alone.

Sign-in depends on [`AXL_UI_AUTH`](configuration.md#ui-sign-in); on a loopback bind there is
none.

### Sessions

The UI keeps you signed in with a session cookie named `axl_ui_` plus 8 hex digits derived
from the server's bind address and `AXL_PUBLIC_URL`. Browsers share cookies between ports of
one host, so two servers on one machine (say `:7420` and `:7421`) each need their own name, or
using one would sign you out of the other. The name stays the same across restarts.

Sessions are stored in the database (by a hash of the cookie, never the cookie itself), so a
restart keeps them and every replica of one database knows them. A session ends 12 hours
after login, or when the sign-in settings change (`AXL_UI_AUTH`, `AXL_ADMIN_SECRET` or the
trusted header). If you press a button or send a form with a session the server does not know
(it expired, or another server overwrote the cookie), nothing is done: the page reloads
with a fresh session and shows **Your session was refreshed, please try again.** Send it
again. (With a sign-in, you go to the login page instead.)

A tab left open across an expired session heals by itself. Its live connection
reconnects, gets a fresh session and asks the page to reload, so the page picks up the new
session's token before you click anything (at most once per 30 seconds); other tabs open on
the same server catch up the same way. A page where you have typed something (a reply, a plan
note) is not reloaded: it takes the new token in place, keeps what you typed, and says
**Session refreshed; your draft is kept.** If a click still
carries an old token (no script, or the reload has not happened yet), it is refused and does
nothing and answers "Missing or invalid CSRF token.". A button then reloads the page, which
shows **Your session was refreshed, please try again.**; after a refused form, the next page
you open shows it. No action is ever performed without the current session's token.

## The top bar

Every page, Engine and Metrics included, shares one bar. From left to right:

- The **axle** logo, which goes back to [Home](#home).
- **Project scope**: one searchable project picker that switches the scope as soon as you
  choose. Before you type it shows **Recent**: **All projects**, the five projects with the
  newest task, message or linked-PR snapshot activity, and the current project when it is
  outside those five. Typing searches every project by org, repository name or both
  (`acme axle`). Projects read **org › name** (`acme › axle`; a local project
  `host › folder`), with the org dimmer, here and on every project picker, the board's cards,
  the task page and the Projects list, so two `axle` repositories in different orgs read
  apart. Every page's project filter is the same picker. Without JavaScript it is a plain
  select with a **Set scope** button. Hidden projects and repositories no GitHub App
  installation can see any more are left out of the picker, the palette and the other
  project pickers, unless one is the current choice. Choosing a scope
  remembers it for this browser (a cookie, changed only by a signed POST), and
  [Home](#home), Needs you (that project's cards and those about no project), the Board,
  [Activity](#activity) and Usage show that project from then on. A page whose address names
  a project (`?project=`) shows that one instead, so a link can still widen a view to All
  projects. [Settings](#settings) opens on that project's overrides; Projects lists every
  project whatever the scope.
- **Home**, **Needs you** with its count, **Board**, **[Backlog](#backlog)** with a quiet
  count of parked tasks (all projects; never the alert colour), **Activity** (messages and
  finished tasks) and **Chat** with its unread count ([Chat](#chat)), then **More**, which holds **Insights** (Usage, Metrics, Engine) and
  **Admin** (Projects, Tokens, Settings, Approve a code) and **Log out**. When the page you are
  on sits under More, it reads **More: Settings** (for example). More works without
  JavaScript.
- **Search or jump** (`⌘K` on a Mac, `Ctrl K` elsewhere): see [Search or jump](#search-or-jump).
- The **Filter this page** box, and the live counts: sessions **live**, tasks **blocked**, and
  items that **need you**. The last links to the [Needs you page](#the-needs-you-page). The
  counts are for every project, whatever the scope. The server computes them once for every
  open tab and keeps them current for 5 minutes after the last page you opened, so moving
  between pages does not recount them. A change shows on the next page at once; the first
  full page after one of your own actions always recounts. Counts that follow only the
  clock (a session going quiet, a snooze running out) catch up within 30 seconds.
- **Wake-ups: on** (or **Wake-ups: paused**): the wake-up kill switch. The button names the
  current state and opens a confirm that says what pausing or resuming does. While paused, no
  agent is woken and work that would have been routed waits in the queue (each attempt is
  logged as skipped, "wake-ups paused"); resuming places the queued work. Each change leaves a
  system note in your inbox.

### Brand, favicon and installing the UI

The logo is the Axle symbol beside the wordmark **axle**. The symbol adapts the HivePipe
mark and follows the theme: a navy route on light, a white one on dark, with an orange
accent. On the navy top bar it is always white and orange. The login and error pages add
"A Reyem Tech product" with the official Reyem Tech logo. These marks are HivePipe and Reyem
Tech property, used with permission, and not covered by Axle's licence (see
`static/brand/NOTICE.md` and, for the README and Helm chart copies, `docs/assets/NOTICE.md`;
a fork must replace them).

The colours are HivePipe's: a Mist page with Navy text and a Navy top bar in the light theme,
deep navy surfaces with Mist text in the dark one. Signal Orange appears only in the logo and
under the current tab; it never marks a state, which keeps its own red, green and amber (each
beside a word). Links use a darker orange (a lighter one on dark) that stays readable. Page
titles, the task title and the wordmark are set in Manrope, a font embedded in the binary (SIL
Open Font License, `static/fonts/OFL.txt`); everything else uses your system font.

Browsers show the symbol as the tab's icon (`/favicon.ico`, plus SVG and PNG icons linked
from every page). The UI is also an installable web app: its manifest at
`/ui/manifest.webmanifest` names it **axle**, opens `/ui/` and gives the app icons, so a
Chromium browser's **Install** (or Safari's **Add to Dock** / **Add to Home Screen**) opens
it in its own window. The manifest and icons load without signing in, as browsers fetch them
without cookies.

### Search or jump

`⌘K` / `Ctrl K`, or the bar's **Search or jump**, opens a palette over the page. Type to narrow
it: **Pages** go to a section, **Settings** match a setting's key (`work.max_parallel_builds`)
or its label and open its row on the Settings page, **Project scope** switches the bar's
picker, and a task id
(`axl-1a2b3c4d`, or its 8 digits) jumps to that task. With a project scope set, only that
project's tasks are found. Arrow keys move through the results, `Enter` opens one (from the
field it opens the first), and `Esc` closes the palette and puts focus back where it was.
Without JavaScript the link opens the same search as a page, `/ui/search`.

When [autonomy](concepts.md#autonomy) is on in a project but held there (a limit window at
`work.autonomy_limit_percent`, no limit reading, the API budget, quiet hours), the bar shows
**autonomy held**, linking to the Projects page that says why (each held project's row, and
its page's Autonomy section).

When autonomy is off for the scope you are viewing, a warn banner under the top bar says so on
every page, and why: "Autonomy is off in your defaults: agents are not woken to keep
working." (with "On in N projects by override." when some projects turned it on), or, with a
project scoped, "Autonomy is off for web (from your defaults)" or "… by this project's
override" (with **Open the override**, its Settings row). Two buttons turn it on in one
click: **Enable for this project** (with a project scoped) sets that project's
`work.autonomy` to chain, and **Enable for all projects** sets your default to chain. Both
save like the Settings row, so the toast offers **Undo**, and the banner leaves at once in
every open tab.

### Keyboard shortcuts

Press `?` (or **Keyboard shortcuts** at the foot of any page) for the list. Shortcuts wait
while you type in a field and while another dialog is open.

| Keys | Does |
|---|---|
| `g` `h` | Home |
| `g` `n` | Needs you |
| `g` `b` | Board |
| `g` `l` | Backlog |
| `g` `a` | Activity |
| `g` `c` | Chat |
| `g` `u` | Usage |
| `g` `m` | Metrics |
| `g` `e` | Engine |
| `g` `p` | Projects |
| `g` `s` | Settings |
| `g` `t` | Tokens |
| `⌘K` / `Ctrl K` | Search or jump |
| `/` | Filter this page |
| `j` `k` | Move down and up a list; `Enter` expands the selected card |
| `⌘ Enter` / `Ctrl Enter` | Send the form you are writing in |
| `Esc` | Close a dialog or menu, or hide an open tip |

Press `g`, then the page's key within a second and a half. The go-to keys load the page like
a click on the bar's link, without a reload.

### Tips

A chip or mark whose meaning needs more than its words (a blocked-by chip's blockers, a
nudge's reason, overlaps, priority, a shipping tag's detail, the top bar's counts, a card's
queued or requested mark and its live or stale owner) carries a **tip**: a short explanation
shown under it while you hover it, when you reach it with `Tab`, or when you tap it on a
touch screen. Screen readers read the tip as the element's description. `Esc` hides an open
tip until the pointer and focus leave it. A chip without a tip is not a tab stop.

### Confirm dialogs

An act you cannot take back (cancel or force-release a task, unlink a PR or a dependency,
revoke a token, scope or code, cancel a handoff, turn autonomy off) opens a small dialog that
names it and says what happens next, with the act's own verb on the button. `Esc` or
**Close** leaves everything as it was and puts focus back on the button you pressed. Without
JavaScript the same button opens the dialog's text and form in place. Acting on several
backlog tasks at once is the exception: it opens a review page instead
([Several at once](#backlog)), which lists every task before you confirm.

### Moving around without reloads

Links, the filter forms and most buttons stay on the page: with JavaScript on, a click swaps only
the page body below the bar, the address bar and the Back and Forward buttons follow, and the
bar, its counts and the live connection stay as they are. The section links start loading when
you press the mouse button, before you release it. A link opened in a new tab, a reload, a
bookmark and a browser without JavaScript get the whole page as before. The project scope,
**Wake-ups** and **Log out** reload the page.

Ack on a done card, Snooze, Dismiss and Archive on a Needs you card, and Unsnooze and Restore
in its Snoozed and Dismissed lists act in place: the card or row goes and the rest of the page,
its scroll position and anything you opened stay. If the action is refused (the card changed
since the page showed it), a short note says why and the card stays. Every count on the page
updates with the action: the top bar's "need you" and the Needs you tab's count, the card's
kind and the Snoozed or Dismissed count on the Needs you page, the board's Needs you strip and
Done column's "N unseen", and Activity's "N unread". A kind whose count reaches 0 hides its
section until the page next refreshes; a restored card comes back with that refresh. Without
JavaScript the same buttons post and come back to the page.

Counts stay live in every tab, including while you are writing a reply or have a card focused
or a list open (which hold back the refresh of the cards themselves): each push of the top
bar's counts also refreshes every count on the Needs you page, the board, Activity and Home,
from the same computation.

The bar's counts are pushed by the server: after a change it works them out once for every open
tab (at most once a second, and every 30 seconds while a tab is open) and each tab swaps them in.
A tab that reconnects gets the latest counts at once. While a tab is open, pages and the Needs you
strip reuse that same computation until something changes, so moving between pages does not
recount Needs you. A change Axle is not told about as an event (rare) shows within 30 seconds.

Relative times ("5m ago") keep counting while the page is open: every 30 seconds they are
rewritten in your browser's language ("5 minutes ago", "vor 5 Minuten"), and hovering one shows
the date and time in your own time zone. Without JavaScript they show the server's short form
as of the page load, with the UTC time on hover.

## Board

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="images/board-dark.webp">
  <img src="images/board-light.webp" width="1440" alt="The board under the top bar: the Board title, a one-line Needs you summary with an Open button, one filter row (Priority, View, Key, New task), then open, claimed, blocked, review and done columns (a Shipping column joins them when a project has delivery stages). Cards show title, status word, project, short id, holder and presence.">
</picture>

The board has five columns: **open**, **claimed** (which also holds `planning` tasks),
**blocked**, **review** and **done** (finished work you have not acked yet). Each card shows the title, its
status glyph and label, the project, the holder and whether its session is live, and a
lease bar. A blocked card shows the first line of its reason under the title ("Blocked:",
or "Blocked on you:" when it waits on you). Work requests from other agents sit in a
**Requested** lane at the top of the open column, marked "requested"; a task that is
approved but waiting for a free session carries a "queued" mark. Open work that
[blocked-by dependencies](concepts.md#blocked-by-dependencies) gate sits in a **Blocked by
other tasks** lane at the bottom of the open column, apart from the work agents can claim
now; each card there carries a "Blocked by axl-1a2b3c4d" chip naming its oldest unsatisfied
blocker by short id, with "+N" for the others and every blocker's title in its
[tip](#tips). When the
last blocker is done, cancelled or at the stage its link waits for (merged, released or
deployed), the live feed drops the chip and the card moves
back to the claimable cards. A parent task shows its
subtasks as a row of stops. When a subtask is added to a running task that already has work
of its own, Axle puts a new parent above it (see
[subtasks](concepts.md#subtasks-across-projects)): the new parent is held by the same
session, so its card sits in **Claimed** with both subtasks as its stops, and the running
task's page shows "Subtask of" the new parent and a "moved under new parent" event. Once its
last subtask closes, that parent moves to **Done** by itself (or **Shipping** while a PR of
its own delivers), and its thread gets a "subtasks finished" note from Axle listing each
subtask's outcome. The board shows the top bar's [project scope](#the-top-bar); it has no
project picker of its own. A link with `?project=` shows that project (or All projects with
`?project=`) without changing the remembered scope. One row above the columns holds the
filters: **Priority** (Any, Urgent, High, Normal, Low), **View** (Detailed or Compact), the
autonomy chip, **Key** and **New task**. With JavaScript, **New task** opens a drawer dialog
beside the board; closing it keeps the draft. Without JavaScript, its disclosure expands the
same form inline. The form lists every project for its lead and **Also involves** choices.
Every card also shows its short id (`axl-…`) and,
once a pull request is linked, a `PR #123` link. With the [GitHub source](delivery.md#github)
on, the card adds, as labelled chips: `CI passing`, `CI failing`, `CI pending` or `no CI`
(while the task is in PR or earlier, each linking to the PR's checks), `Queued #2` (the open
PR's place in its merge queue, as the delivery engine last read it; its [tip](#tips) gives the
entry's state), `merged 2h ago`
(linking to the merge commit), `PR closed unmerged`, `merged into <branch>` or
`stack closed at #12`, `follows #12` (merged into a stack parent's branch, waiting for that
parent to merge), `PR #30: stack closed at #20` (another PR of the task's stack is stuck,
linking to that PR; the current PR's chip stays as it is), and
`stalled · GitHub token rejected` when the project's GitHub source is unhealthy. A task moved
by a [generic signal](delivery.md#released-and-deployed-generic-signals) shows its version
(`v1.4.2`, linking to the release) and `deployed production 20m ago` (linking to the
deploy); `deployed staging` is a quiet extra on a card still waiting for the required
environment. The board shows top-level tasks only, so a parent's card also names the
versions its subtasks were released in, such as `v0.1.9 (subtask)` linking to the release:
newest first, one chip per version (a version the parent's own release chip already shows
is left out), at most two and then `and N more`. A held task
whose reserved paths (declared, or changed in its open PR) overlap other live work in its project shows an **overlaps N** chip
(N other tasks; its [tip](#tips) says what it means; see
[file reservations](mcp-tools.md#file-reservations)). A task whose branch changes the same
code as another live task's shows **overlaps #390 (same code)** (the other task's open PR,
else its short id; `+N` for more; see [region overlap](delivery.md#region-overlap)).

A current main-red CI hold shows **held: main is red**. The engine applies the hold only when
it has complete evidence that every current failing check also fails on the default branch.
The engine clears the active hold when the PR has its own failure or the default branch
recovers; otherwise the hold expires after six hours. Once cleared or expired, the ordinary
CI state is shown.

A task that is not normal priority shows a **priority chip** in words: `urgent priority`,
`high priority` or `low priority` (normal shows none). It is a different chip from **urgent**,
which means urgent mail in the task's thread; a task can carry both. See
[task priority](concepts.md#tasks-are-threads).

**Priority** under the board bar filters the board: **Any** (the default), **Urgent**, **High**,
**Normal** or **Low**. The choice is kept in the page address (`/ui/board?priority=high`),
together with the project filter and any expanded columns, so the column refreshes, **Show N
more** and the Detailed / Compact switch keep it. Every column, its header count and the Done
column's counts show only that priority. An unknown value is refused ("Priority is low,
normal, high or urgent.").

When a project has [delivery stages](delivery.md) enabled, work in delivery sits in one
**Shipping** column between review and done (the default; the
[`ui.board_delivery_layout` setting](#settings) brings back one column per stage, below).
Shipping holds every `delivering` task, and also every claimed task with an open linked pull
request: agents keep a task claimed through its review rounds, so such a task is in PR in all
but status and shows here instead of in **Claimed**. Its status does not change; a blocked or
in-review task with a PR stays in **Blocked** or **Review**, because waiting on someone
matters more. Each card carries a tag saying what it waits on:

| Tag | Meaning |
|---|---|
| `Ready to merge` | Delivering and in PR, and every open pull request of its stack is ready: GitHub has read it, CI passes, it merges cleanly (`clean`, or `has_hooks`), no reviewer asked for changes, no review thread is unresolved, the review cap is not reached, and it is not in the merge queue. A green outline. |
| `Ready to merge · high risk` | Ready, and auto-merge's newest decision on the card's PR, at its current head, found a high-risk path (on it, or on a PR below it in the stack): auto-merge leaves the merge to you. The task page's auto-merge panel names the paths. |
| `Ready to merge · high risk · approved` | Ready and high risk; the task page has an owner approval scoped to the current PR changes. A small in-scope follow-up push keeps the approval. |
| `Ready to merge · high risk · approval needed again` | The approved PR changed beyond its approved scope or growth allowance; use Approve merge on the task page after reviewing the new changes. |
| `Ready to merge · low risk` | Ready, and that decision cleared every auto-merge gate, risk included: auto-merge takes it. It shows only while `delivery.auto_merge` is `on`, not paused for the project and not paused on any open PR of the stack; a shadow-mode "would merge" sends nothing, so it names no tier. A PR stacked on another PR (its own task's or another task's) whose decision is "covered by" the PR below it is low risk only while that PR's own decision, at that PR's current head, sends the merge (which needs a write credential for the repository); high risk when that PR is; no tier otherwise. With no such decision at the head (auto-merge off, a push since, or a decision that stopped before or after the risk gate) the tag says only `Ready to merge`. |
| `Removed from queue · <reason>` | The latest merge-queue removal is still at the PR's current head and the PR has not rejoined the queue. Its danger-tone badge tooltip shows GitHub's reason, failed jobs and first failed test when available; a stacked follower names the lower PR whose failure removed it. A new push or re-queue clears the badge. |
| `needs your merge · <reason>` | Delivering and in PR: the pull request waits for your merge, and the reason says what still stands in the way (below). Without a GitHub read (or for a project not on GitHub) it says only `needs your merge`. |
| `PR open · agent working` | Still claimed, with an open PR: the agent is working through review. |
| `merged · waiting for release` | Merged; waiting for a release. |
| `released · waiting for deploy` | Released; waiting for a deploy. |
| `deployed` | Deployed; waiting for the rest of its delivery (its subtasks). |
| `shipping` | Delivering, but its project has no delivery stages. |
| `stuck · PRs closed` | Delivering, and every pull request of the task was closed without merging, so it can never leave In PR on its own ([stuck delivery](delivery.md#stuck-delivery)). Danger tone; it sorts first, with the cards that need you. |
| `stuck · no releases` | Merged, in a project whose Released stage has a No releases card: it waits on a release the project never records. Danger tone; it sorts first. |

The reason names the most important problem across the stack's open PRs, in this order:
`removed from queue`, `N unresolved review threads` (on any head, outdated ones included, as
auto-merge counts them; read from the PR's last snapshot), `in merge queue #N`, `draft`, `conflicts`, `CI failing`, `changes requested`, `review cap
reached`, `behind <default branch>`, `merge blocked` (a branch protection rule), `CI running`,
`review pending` (no review yet: no pull request review, no Codex round on the current head
(its summary comment counts when it reports no findings) and no review carried to it; a review round Axle asked for on the current head that
Codex has not answered; a PR Codex reviewed before a push, with no round on the new head and
no review carried to it; or GitHub's merge state `unstable`), `no CI`. A draft PR says
`draft` (GitHub reports it as a blocked merge state; the PR row keeps the word `draft`). When the
problem is on another PR of the stack than the card's own, it is prefixed with that PR
(`needs your merge · PR #12: conflicts`). The badge is never looser than the engine's own
clean check for `delivery.auto_complete` on what the PR rows carry; it is stricter in that it
also wants GitHub's merge state to be clean.

The tag follows the furthest stage the task has reached. Cards that need you come first:
`Ready to merge`, then the ones waiting for your merge with a reason, then a plain `needs your
merge`, with any card that has urgent mail among them. Then `PR open · agent working`, then merged, released and deployed; within each, higher priority first; ties keep
the usual order. Shipping is capped
like the other columns (below). A board with no delivery stages and nothing in delivery
shows no Shipping column.

With `ui.board_delivery_layout` set to `stages`, the board instead adds one column per stage
(**In PR**, **Merged**, **Released**, **Deployed**) between review and done, and the claimed
tasks with an open PR sit in **In PR**. Filtered to one project, the board shows
that project's stages; unfiltered, the union, and each task sits only in its own project's
column. A task that spans the filtered project but belongs to another sits in the board's
nearest stage column at or below its own, keeping its own stage word, or in **Review** when
the board has none. A card in a stage it has not reached yet reads "waiting for Released".
Stage columns show every card, with no cap, higher priority first. Without stages the board
is unchanged.

Open, claimed, blocked, review and shipping each show at most **12 cards** (the
[`ui.board_column_cap` setting](#settings), per project on a filtered board), the ones asking for
attention first: urgent mail in the task's thread, a plan awaiting you, blocked (the task or
one of its subtasks), in review (likewise), a lease expired or under a fifth left; then by
priority (urgent, high, normal, low), so an urgent task is never hidden behind the cap by
normal work; then the column's usual order. The Requested lane lists higher priority first,
then oldest. The done column ignores priority (newest first). The header always counts every task in the column. **Show N more**
under a capped column shows the rest, and **Show top 12** caps it again. The open column's
**Blocked by other tasks** lane has the same cap and its own **Show N more** and **Show top
12**; its count is every gated task. Your expanded
columns are kept in the page address (`/ui/board?expand=claimed`; Shipping is `delivering`,
the Blocked by other tasks lane `blocked-by`), so they survive live
updates and reloads, and a link to that address opens the board the same way. While you type
in **Filter this page**, the board fetches every card first, so the filter searches all of
them, not only the 12 shown.

**Detailed** / **Compact** beside the Key switches the card view for you (kept in a cookie
for this browser; until you pick one, the layout of the `ui.default_view` setting applies). Compact shows each task as one row: the status glyph with its word, the
title cut to one line (hover for the full title), the project (only on **All projects**), the
holder (`harness@host`, or "open" when nobody holds it), the lease time left, and then only
the chips that ask for attention: the priority chip, **urgent**, **plan awaiting you**, **blocked on you** (its
[tip](#tips) has the start of the reason; when the task is blocked on someone else, its status word carries it),
**N blocked** and **N review** for subtasks, **overlaps N** when its reserved paths overlap
other live work, the lease turning into a chip when under a fifth
is left or it has expired, and "3/5" for a parent's subtasks done. A Done row keeps a small
**Ack** button at its end. A delivering row also shows its stage word, "waiting for …" in a stage it
has not reached, and its `PR #123` link.

The done column holds finished top-level tasks you have not seen, newest first, at most 50.
Its head reads "N unseen". **Ack** under a card hides that task from the board; **Ack all**
hides exactly the cards shown (it reads "Ack 50 shown" when more are unseen than fit). Acking a parent also acks its done subtasks, and a subtask that finishes later under an acked top-level task is acked with it. Acking changes nothing about the task: it stays done and
stays in Activity's [Finished tasks](#finished-tasks). Work finished more than its project's
[`done.auto_ack_days`](#settings) days ago (default 7; 0 never) leaves the column by itself; a muted line, "N auto-acked, unseen"
(top-level tasks only, like the column), links to the Finished tasks list of those tasks, and **Finished tasks →** opens all of them.
Acking is a human action: agents cannot ack.

### Key

Click **Key** for the legend.

<img src="images/board-key.webp" width="1440" alt="The board's Key panel open, listing each status glyph (open, planning, plan awaiting you, claimed, blocked, review, done) with its meaning, and the lease bar, subtask stops, live and stale markers and project line colours.">

| Mark | Meaning |
|---|---|
| open | Waiting for an agent to claim it. |
| requested | Another agent asked for this work. It waits in the Requested lane at the top of the open column for your approval and cannot be claimed yet. |
| queued | Approved or started, and waiting for a free session to take it. |
| blocked by other tasks | Open, but its blockers are not done, cancelled or at the stage each link waits for yet. It waits in the open column's lane of that name, and nobody can claim it. |
| Blocked by axl-1a2b3c4d +1 | The task it waits on (its short id) and how many more; its [tip](#tips) has their titles. It clears when each is done, cancelled or at its link's stage. |
| planning | Held by an agent writing a plan; no work starts until you approve it. |
| plan awaiting you | The plan is waiting for your Approve or Request changes; its lease does not run. |
| Auto-approves in 12 min | [Automatic plan approval](configuration.md#automatic-plan-approval) approves this plan at the time beside it (UTC) unless you press **Stop**. Then **Auto-approval due**, and **Auto-approval overdue** a minute later, with the next try when an attempt failed. |
| Auto-approval stopped · Needs manual review | You stopped it, or a gate failed (the plan panel lists why): approve or request changes as usual. |
| claimed | One agent holds it under a lease. |
| blocked | Stuck; waiting on someone. |
| review | Finished work awaiting a check. |
| done | Finished; on the board until you ack it or it auto-acks. |
| urgent priority | Set by you: agents and autonomy take it before anything else waiting. Not the same as urgent mail. |
| high priority | Picked before normal work; sorted above it in each column, after cards that need you. |
| low priority | Picked after normal work. Normal priority shows no chip. |
| fixing: codex@mini / follow-up open | Its owner is away and a [follow-up](delivery.md#follow-ups-any-agent-can-claim) subtask fixes its PR: another agent holds it, or none has claimed it yet. |
| nudge 2 of 3 | Autonomy woke the idle agent holding this task twice; after the third without progress it also shows the task to you as **No progress**, and keeps nudging (past 3 the chip reads "nudge 4 of 3", and so on). |
| Running on macmini (claude-code) / Queued for the fleet | A [fleet](#fleet) node runs this task, or it waits for one. The task page links the run. |
| Autonomy: pick up / Autonomy held | The board bar's autonomy chip: the mode and the harness limits (filtered to one project), or how many projects have it on and how many are held. Held names what stops it. Links to Projects. Axle computes it in the background (every 30 seconds and shortly after a change); when what it shows is more than 45 seconds old it adds a muted "as of 10:12:04". |
| Ready to merge, needs your merge · reason, PR open · agent working, merged · waiting for release, released · waiting for deploy, deployed, shipping, stuck · PRs closed, stuck · no releases | The Shipping column's tags: what a card waits on (see above). |
| lease | Bar length is the time left on the claim; amber when under a fifth remains. |
| subtasks | One stop per subtask, in order; hover a stop for its title. |
| v0.1.9 (subtask), and N more | A parent's subtasks were released in these versions (newest first); the parent's own version is its plain version chip. |
| live / stale | The holder's session sent a heartbeat in the last 90 seconds, or has not. |
| line | Each project has its own colour. |

### Queue

**Queue** beside **Columns** at the top of the board bar (`/ui/board/queue`, keeping the
board's project filter) lists open tasks grouped by priority, urgent first, numbered with the
reason each comes where it does ("unblocks 2 tasks", "high priority", "ranked by hand", "oldest
open"). It shows the general [pick order](concepts.md#autonomy), not a guaranteed autonomy
offer sequence: a task is skipped for a session whose agent declares one of its required
capabilities incapable, and within a priority the
remaining offers are ordered by capability fit with an age bonus. Chain chooses the best-fitting task separately for each
recipient. Session availability and wake gates can also change what is offered. Like the board's
columns it updates live as tasks change, except while you are dragging a row.

Rank a task within its priority by dragging its **drag** handle, or with its **Move up** and
**Move down** buttons (keyboard and screen readers; they work without JavaScript too). The
new position is announced ("Moved “…”: now 2 of 5 in normal priority.") and the focus stays
on the moved task. Ranked tasks come before unranked ones in their priority; a rank does not
lift a task above one that others wait on. **Clear rank** puts a task back among the
unranked, oldest first. Ranking changes only the order: it records no task event and does
not change the task's version. Only you rank tasks, except an order you approve: agents
cannot rank, but a [reprioritize plan](#a-projects-page) proposes a new order that Axle
applies when you approve it.

### New task

**New task** opens a drawer dialog with a form: a **lead project** (whose agents claim and
coordinate the task), **Also involves** (other projects subtasks may go to), a title and
details, and **Plan first — I approve before work starts**, ticked by default, and a
**Priority** (urgent, high, normal or low; normal is selected). See
[the plan gate](concepts.md#the-plan-gate). **Start now — wake an idle agent to begin** is
also ticked by default: the task is routed to a free session at once. Untick it to create a
plain open task that waits to be claimed. **Add to backlog — agents will not start it until
you press Start** parks the task in the [backlog](#backlog) instead; Start now is then
ignored.

The form also takes the task's planning estimate: **Planning size** (XS to XL; left at
"M (default)" the task is sized M), a **Size rubric** to open beside it, an optional **Size
rationale**, and **Required capabilities**, comma separated identifiers such as `rust,
postgres`. Size is advisory and never changes who can claim the task; a requirement only
keeps out an agent whose declared profile says `incapable` (see [task sizing and
fit](mcp-tools.md#task-sizing-and-fit)). All four are optional.

<img src="images/new-task-form.webp" width="1440" alt="The New task form: lead project select, Also involves checkboxes for other projects, title, details, priority and ticked Plan first and Start now checkboxes.">

## Backlog

**Backlog** (`/ui/backlog`, after Board in the bar) holds the work parked until you press
Start: tasks created with **Add to backlog** or by agents with `backlog: true`, and the
follow-ups `task_complete` files. Agents never claim, are woken for or are offered them (see
[the backlog](concepts.md#the-backlog)). It follows the top bar's project scope like the
board; across all projects each project has a heading. The board shows none of these tasks.

Each project lists **Started or being planned** first (an epic started with subtasks still
parked, a task sent to be planned with "Plan being written by …" or "Plan waiting for you"),
then the **parked** items, numbered in your order: ranked first, then oldest first, so a
roadmap created in order reads in order. Each row says, in words, its priority when not
normal, its plan ("No plan", "Plan approved"), what blocks it ("Blocked by axl-… · in
backlog"), the docs it names, "Parked by Axle: keeps being released" when
[Axle parked it](configuration.md#fruitless-releases), and who created it when. An epic (a task with subtasks) reads
"Epic · 2 of 6 started" and expands to its subtasks, the parked ones first with their own
buttons, the others with their status word. The first 200 items show; **Show all** lists the
rest. The page updates live as tasks change, except while you drag a row. **Filter this
page** narrows the rows shown (an epic's row matches on its subtasks too), hides a project
with no match and says when nothing matches; it searches only the rows on the page, so use
**Show all** first to search past the first 200. The [Queue](#queue) filters the same way.

Each row's buttons:

- **Plan this** (no approved plan yet): an agent writes a plan only. The task joins the board
  marked **Plan only**; approving the plan (**Approve plan (stays in backlog)**) brings it
  back here with the plan kept. An eligible live session is woken with a plan-only prompt;
  claiming the task starts planning, not implementation. A task with a `blocked-by` blocker
  still open waits for it: its history names the blocker, and the plan-only wake goes out
  once the blocker is done.
- **Start**: the task becomes ordinary work the wake queue places on an idle session under
  the usual caps, the session that parked it included. On an epic it starts every parked subtask: a confirm dialog says how many
  and how many wait on blockers still parked. Leaves become work; the epic and any subtask
  with subtasks wait as containers.
- **drag**, **Move up**, **Move down** and **Clear rank**, as in the [Queue](#queue), within
  the project (or within the epic for its subtasks).

**Several at once.** Each parked row (an epic's parked subtasks too) has a checkbox; the bar
above the list counts what you ticked ("3 selected", and "1 hidden by the filter" when the
filter hides some of it) and offers **Start selected**, **Plan selected** and **Select all
shown** (the visible top-level rows). Ticks survive the live refresh. Either button opens a
review page that changes nothing: the tasks the action will take, with what each starts
(subtasks included, blocked ones, and "It requires a plan: an agent plans it first"), the
ones it skips and why (not in the backlog, plan already approved, nothing to start under a
task being planned only), and one button, **Start N tasks** or **Request N plans**, beside
**Cancel**. Confirming runs Start or Plan this on each task in turn, each on its own, so one
refusal never stops the rest, and lists what happened to each ("Started (+2 subtasks)",
"Started with axl-…" for a subtask an epic above it started, "Plan requested", "Skipped: …")
under a count such as "3 started, 2 skipped". At most 50 tasks go at once. Wakes follow the
usual caps, as for one task.

An approved [reprioritize plan](#a-projects-page) reorders the parked items too: the tasks it
names first, in its order, then the rest in their order. Priority still does not order the
backlog; a priority the plan gives a parked task is set all the same.

**The React Backlog** (served at `/ui/backlog` with the [React UI](#react-ui) on; the above is
the classic page, `?classic=1`). The same rows in two dense tables: **Started or being
planned**, then **Parked** with its order (`3`, and `3.1` for an epic's first subtask, listed
under it), the task with its short id and facts in words, its plan, priority, project (with
All projects) and who created it when. **#**, **Task**, **Priority** and **Created** sort on a
click (again reverses); **Filter** narrows the rows by title, id or fact. Every row has the
whole backlog (no **Show all**), and the page re-reads as tasks change.

Tick rows to act on them; the actions are in the page head, only those the selection allows:

- **One task:** **Start** (a confirm naming how many tasks it moves when it starts subtasks
  too, "Start 3 tasks…"), **Plan this** when no plan is approved, **Move up**, **Move down**,
  **Clear rank** when it has one, and **Open the task**.
- **Several:** **Start N tasks…** and **Request N plans…** open a confirm listing what each
  will do and what is skipped and why, from the same preview as the classic review page;
  confirming runs it and one notice gives the count ("3 started, 1 skipped"). More than 50
  run in batches of 50, one after another, under the one confirm and one notice. **Clear
  selection** unticks all. **Select all shown** (the header's box) ticks the filtered rows.
- Nothing ticked: **Refresh** and **Open the classic page**.

A change someone made meanwhile answers "it changed meanwhile" and the list re-reads. On a
phone each row is a card; **Select** (or a long press on a card) shows their checkboxes, and
while any is ticked a bar at the bottom says "2 selected" with the same actions. Drag to
reorder stays on the classic page.

**Cancel task** and **Move to backlog** are on the [task page](#task-page): Move to backlog
takes an open task nobody holds, or one being planned from the backlog. A backlog task's page
shows the status **backlog**, its approved plan as "Approved plan · kept for when you start
it", and **Plan this**, **Start** and **Cancel task**; the docs it names are listed by name.
On the board, a started epic's subtask stations mark the ones still parked "backlog".

## Metrics

**Metrics** (`/ui/metrics`) opens with **At a glance**: a tile each for merged
PRs and the feature cycle time p50 (each against the previous period), follow-ups per 1,000 merges, the owner wait p50 of each kind (Ready to merge, Plan approval,
Blocked on you), first push to deployed p50, review rounds p95, the flake rate and
the tasks stalled now. A tile shows the value for the period and its change from
the previous one in words, and the first seven a 12-week sparkline (review rounds,
flake rate and stalled work keep no weekly history, so their tiles have neither).
The Cycle time section adds a bar per stage, and Review rounds a histogram of
pull requests by rounds (1, 2, 3, 4, 5+) with the counts written out beside it.
The charts are drawn by the vendored [uPlot](https://github.com/leeoniya/uPlot)
(pinned in `static/vendor.json`) in the chart series colours (`chart-1` to
`chart-6`, red for blocked or failed and green for merged; the same category
has the same colour on every chart), show the values under the pointer, and are
images with their values in the `aria-label`. Where a narrow chart has no room
for every period's label, the labels wrap and every second (or third, …) is shown,
always including the newest. A chart of several series has a
legend naming each one beside its swatch, its lines are named at their ends, and
its numbers are folded under **Weekly numbers** (**Daily numbers** for work in
progress); the tables and counts say the same, so without JavaScript the page
loses only the pictures.

Velocity and feature flow follow the tiles ([definitions](process-metrics.md#velocity-and-feature-flow)):

- **Throughput**: merged PRs in the period and by conventional type (`feat`,
  `fix`, `perf`, `refactor`, `docs`, `test`, `chore`, `revert`, other), merged
  PRs per week stacked by type, and lines added and deleted per week.
- **Pull requests: lead time and size**: opened to merged and lines added plus
  deleted, p50 and p90 per week.
- **Feature flow**: features done, their cycle time p50 and p90 per week done,
  where their time went per week (agents working, blocked on others, blocked on
  you, waiting for plan approval, in review or delivering, ready to merge), and
  steps per feature (0, 1, 2, 3–4, 5+) against cycle time.
- **Work in progress**: the tasks with any time claimed, blocked, in review or
  delivering on each day.

After Delivery health, cycle time, review rounds and CI failures come **Merge
queue** (runs, which are merges plus dequeues, per week by outcome; the failure
rate, dequeues for failed checks over merged plus dequeued; and dequeues by
GitHub's reason) and **Releases** (releases per week, the days between a
project's releases, and merged to released per task, p50, p90 and the share over
24 hours).

Then comes **Delivery health**: the follow-up
rate (merges reverted or fixed forward within 7 days, per 1,000 merges) with
its parts, the previous period and a 12-week strip, then **Time waiting for
you**: the p50, p90 and sample count of waits for your merge (Ready to merge),
your plan approval and your answer to a block, against the previous period and
over 12 weeks, and **First push to deployed**: the p50, p90 and sample count of
the time from a task's first push to its deployment, the same way. Each of the
three is its own block; its 12-week tables are folded under **Weekly numbers**.
Below it, it shows completed cycle times, in-progress ages, review rounds by pull
request (with their 95th percentile), failing checks, observed same-head CI
recovery and current stalled work. Review rounds and failing checks show the 10
with the most rounds or failures; **Show all N** (`?rounds=all`, `?checks=all`)
lists every one, and **Show top 10** goes back, both keeping the project and
period. Select a project or all projects and a 7-, 30- or
90-day period. Project-scoped merge metrics attribute a merge to its linked task's
project when available, and otherwise to its stored project; a project merged into
the selected project is included under that scope. All-project views keep unassigned
merges. The stall snapshot uses the current settings, and the refused wake count
covers the selected period. [Metric definitions](process-metrics.md)

**Guardrail rules** lists each [`axl check`](guardrails.md) rule that blocked or was
overridden in the period: how many runs it **Blocked** (failed with no reason) and how many
it was **Overridden** (failed with a reason), most blocks first. A rule overridden at least
as often as it blocks reads **often overridden: may be too strict** in the Reading column.
Each row's anchor is `#rule-<id>` (characters other than letters, digits, `-` and `_` become `-`), which the task page's Checks panel links to.

## Server health

**Server health** (`/ui/admin/health`, linked from [Settings](#settings)) shows how this
server process is doing, for the instance admin. It only shows readings; alerts come from
Prometheus ([Monitoring](monitoring.md)). The readings are kept in memory by the server
itself, so the page works without `AXL_METRICS_BIND` and on SQLite; they start empty at
each restart and cover at most the last hour.

- **Server:** version, uptime, database (SQLite or Postgres), live sessions, open live
  streams (web UI pages and agent bridges) and whether the Prometheus listener is on.
- **Database pool:** its size, open, in-use and idle connections, and the 95th percentile
  wait for a connection over the last 15 minutes and the last hour, with the checkout count.
- **Routes, last 15 minutes** and **Routes, last hour:** per route pattern
  (`/ui/tasks/{id}`, never a raw path), the requests, the 50th, 95th and 99th percentile
  time to the response headers, and store calls per request on average. Slowest p95 first.
  The percentiles are read from fixed buckets (1 ms to 30 s), so they are estimates; a value
  shown as `> 30.00 s` lies above the last bucket. Each minute keeps up to 128 routes;
  further routes in that minute count under **(other routes)**.
- **Background loops:** each loop (`wake`, `autonomy`, `handoff`, `delivery_engine`,
  `outbox_relay`, `autonomy_snapshot`, `outbox_prune`) with when its last pass ended, how
  long it took, its passes since the start, and its failed passes in the last hour and in
  total. A loop that only the leader runs reads `never` on another replica.
- **Recent slow requests:** the newest 50 web UI requests slower than
  `AXL_SLOW_REQUEST_MS`, as the `slow ui request` log line has them: total, store time,
  store calls, pool wait and checkouts, and the slowest store methods (`method ×calls time`).
- **Table rows:** the tables that grow with use (as `axl_table_rows`).

Readings that need the database (live sessions, table rows, the top bar's counts) wait at
most 2 seconds each and read `unavailable` when the database cannot answer in time; the
rest of the page comes from memory and still renders during a database outage.

The page does not refresh by itself; **Refresh** reloads it. Under `axl serve` whoever can
sign in to the web UI is the server's owner and so its instance admin. A program that embeds
Axle and serves tenants from one process takes the page away from their sessions
(`AppState::without_instance_admin`): it then answers 404 and Settings has no link to it.

## Searchable pickers

Pickers over lists that grow (Usage's **Agents**, New message's **To**, a task's **Link a
task** and **Move under a parent**, Engine's **Repository**) start short (Agents and To
with the 20 most recently active agents, the task and repository pickers with only the
current choice) and, as you type, ask the server for matches (`GET /ui/options/{kind}?q=`, signed in like any
page). The answer is the best matches first, at most 20 (`limit=`, up to 50): names that
start with what you typed, then those that contain it, then the most recently active agents
and most recently updated tasks. Case never matters; project and repository names also
ignore accents (`senal` finds "Señal"), while agent and task names match accents as typed.
A task matches its title, its short id, or a pasted id or page link. A repository is a
project's `owner/name` (`github.com/acme/mono/web` is `acme/mono`), listed once however many
projects share it. A search follows the
project scope like a page does: `project=` in the request picks a project (blank for All
projects), else the remembered scope applies; the pickers above search All projects.
Without JavaScript each picker is a plain select of what it started with, so linking or
moving a task under a parent needs JavaScript.

## Component gallery

With `AXL_UI_GALLERY=1` ([configuration](configuration.md)) the server also serves
`/ui/components`: every UI component (logo and endorsement, project pill, state marks, chips, project picker,
table, list, card, confirm dialog, form rows, settings section, empty, loading and error
lines, flashes and toasts, composer, adopt notice) in each of its states, for reviewing a UI
change in both themes. It is off by default.

## React UI

The web UI is moving to a React app in `ui/` (see `AGENTS.md`, "Web UI"), page by page. The
binary embeds its bundle; a page it has taken over serves the React page, the rest stay
classic. Today that is **Usage** (`/ui/usage`), **Chat** (`/ui/chat`), the
**[Backlog](#backlog)** (`/ui/backlog`), **[Needs you](#the-needs-you-page)** (`/ui/needs`) and the
**task page** (`/ui/tasks/{id}`, see [The React task page](#the-react-task-page)).

- **Kill switch.** `AXL_UI_REACT=off` ([configuration](configuration.md)) serves every
  migrated URL's classic page again; `?classic=1` does it for one request (each React
  page's **Open the classic page** links there, and the React task page's thread links to
  the classic page to post). Classic pages stay until their React page
  has shipped two releases.
- **Shell.** The server renders the page around the app: your session's CSRF token in
  `<meta name="csrf-token">`, the scope the page starts in in `<meta name="axl-scope">`
  (empty for All projects: the URL's `?project=` when it names one, an id or key as the
  classic pages take it, blank for All projects, an unknown one a 404; else the remembered
  project scope), `<meta name="axl-logout">` when the UI has a sign-in, the owner's theme (`data-theme`) and your card density
  (`data-density`, from the Board's Detailed/Compact choice) on `<html>`, so nothing flashes,
  and the bundle at hashed, immutable URLs under `/ui/static/react/`. It has no inline script,
  so the page CSP is the classic pages' own.
- **API.** The app reads and writes through the operator API mounted at
  `/ui/api/v1/operator/…` with your session cookie: you act as the owner, and history says
  "you" as on the classic pages. Every write needs the session's `X-CSRF-Token` and a
  same-origin `Origin`, or it is a 403; a bearer token is not accepted there (use
  `/v1/operator`, which stays bearer-only). Its event stream,
  `/ui/api/v1/operator/events`, ends once you log out.
- **Not built.** A binary built without node (`cargo build` with no `ui/dist`) embeds a stub:
  a migrated page then says "React UI not built" and links to its classic page. Build the UI
  with `just ui-check` or `npm ci && npm run build` in `ui/` and rebuild axl. Releases, the
  Docker image and the crates.io package always carry it (`AXL_REQUIRE_UI=1`).
- **Top bar.** Every React page has the same navy bar. From 1024 px wide, left to right:
  the logo, **Scope: All projects** (or `org › repo`), the six sections (Needs you, Backlog
  and Chat with their counts), **More** (Insights, Admin, **Keyboard shortcuts**, and **Log
  out** when the UI has a sign-in), **Search or jump** with its key, the counts (**N need
  you**, **N blocked**, **N unread**, each a link, for every project whatever the scope), and
  **Display**. The counts come from the operator API's `needs` and `stats`, re-read on each
  event that touches them and when the tab regains focus; Needs you is also re-read every
  minute while the tab is visible, so a snooze running out shows within a minute; **live** and
  **autonomy held** and the Wake-ups switch are on the classic bar only for now.
- **Scope.** The Scope button opens the project list in a dialog: **All projects** first,
  then every project as `org › repo`, searchable by org, repository, name or key (hidden
  projects are left out unless one is the scope). Choosing switches at once: it sets the
  same cookie as the classic picker (`POST /ui/scope`), so classic pages follow it, and the
  page re-reads its data.
- **Display.** Offers only the switches that change something: the two other themes
  ("Use the dark theme", "Follow the system theme") and the other density. The theme is the
  owner's `ui.theme` setting, as on Settings; the density is this browser's card density
  cookie, as the Board's Detailed/Compact switch sets it. The page changes at once; if the
  theme cannot be saved, a toast says so and the page goes back.
- **Search or jump.** `⌘K` / `Ctrl K` or the bar's button. Before you type it lists every
  page (with its `g` key); typing narrows the pages, offers matching projects under
  **Project scope** (choosing one switches the scope), and searches task titles in the
  current scope (`tasks?title=`, from two letters). A short id (`axl-1a2b3c4d` or its 8
  digits) offers **Find task axl-…**, which opens the classic search for it. Arrow keys move,
  `Enter` opens (from the field, the first result), `Esc` closes and puts focus back.
  `?` lists the shortcuts; `g` and a key goes to a page, as on the classic pages. They wait
  while you type in a field or a dialog is open. `/`, `j` `k` and `⌘ Enter` come with the
  React pages that have a filter, a list or a form.
- **Live updates.** Each React page holds one event stream (`/ui/api/v1/operator/events`).
  An event re-reads only what it touches (a task change: that task, the lists, Needs you and
  the counts; a message: the inbox, the chats, the threads, Needs you and the counts; and so on), a
  burst at most once per quarter second. If the connection drops, a line under the bar says
  **Live updates paused: reconnecting**; it reconnects by itself (backing off to every 30
  seconds) and then re-reads everything. After you log out in another tab the page goes to
  the login page.
- **Not signed in.** When the page cannot read anything (the session ended, or the preview
  has no token), the page's place says **Not signed in**, why, and what to do (**Sign in**,
  or how to give the preview a token) instead of showing errors; the counts read **Counts
  unavailable**.
- **Phone.** Below 1024 px the bar is one row, the logo, **Search or jump** and **Menu**,
  with the counts in a second row that always stays. **Menu** opens a sheet with the scope,
  every section (with counts), the Display switches, Keyboard shortcuts and Log out. Search
  or jump and the scope list fill the screen, the field at the top so the on-screen
  keyboard never covers it or the first results.
- **Small screens.** From 360 px up the React pages are one column; a page's actions collapse
  to its primary action plus **More actions**; dialogs become bottom sheets below 640 px;
  tables become one card per row; charts stretch to the width. A touch screen gets 44 px
  targets (a mouse keeps the dense sizes), and tooltips also open on a tap or on focus.

### React UI preview

Beside production, the React app also runs as a preview that reads the live server:

```sh
just ui-preview    # builds ui/ and serves it on http://127.0.0.1:4173/ui/
```

The preview serves the built bundle under the server's own page CSP, and forwards
`/ui/api/*` to the operator API of `AXL_PREVIEW_TARGET` (default
`https://axle.cac-1.reyem.tech`) with an operator token, so it shows real data:

- It forwards `/ui/api/v1/operator/*` only; any other path answers 404, so the token never
  reaches another `/v1` route.
- It is **read-only**: anything but `GET` and `HEAD` answers 405 unless
  `AXL_PREVIEW_WRITES=1` is set.
- It drops the browser's `Origin` and `Cookie` and adds `Authorization: Bearer
  $AXL_PREVIEW_TOKEN`. The token stays in the Vite process; it never reaches the bundle.
- It answers only `127.0.0.1` and the hosts in `AXL_PREVIEW_HOSTS` (comma-separated,
  default `macmini.softshell-bull.ts.net`), for publishing it on the tailnet with
  `tailscale serve`.
- It reads `AXL_*` variables from `.env.local` in `AXL_PREVIEW_ENV_DIR` (default `ui/`), so
  every worktree can share one token file.

`/ui/dev/gallery` shows every component in every state, with theme and density switches and
the page parts at a phone's width (390 px). The preview builds it in (`VITE_GALLERY=1`); the
production bundle leaves it out, and a server serves it only with `AXL_UI_GALLERY=1`.
`just ui-dev` runs the Vite dev server (port 5173) with the same proxy; it injects styles for
hot reload, so it cannot run under the CSP.

**Minting the preview token (owner).** It is an operator device login
([HTTP API](http-api.md#post-v1loginstart-and-post-v1loginpoll)):

```sh
S=https://axle.cac-1.reyem.tech
curl -s $S/v1/login/start -H 'Content-Type: application/json' \
  -d '{"host":"ui-preview","purpose":"operator"}'
# Open the verify_url it prints (/ui/connect), check the user_code, choose role "device"
# and approve. Then, no faster than every 7 seconds until it answers with the token:
curl -s $S/v1/login/poll -H 'Content-Type: application/json' \
  -d '{"device_code":"<device_code>","purpose":"operator"}'
mkdir -p ~/.config/axle/ui-preview
( umask 077; printf 'AXL_PREVIEW_TOKEN=%s\n' '<token>' > ~/.config/axle/ui-preview/.env.local )
chmod 600 ~/.config/axle/ui-preview/.env.local
AXL_PREVIEW_ENV_DIR=~/.config/axle/ui-preview just ui-preview
```

**The preview acts as you.** Anyone who can reach its port reads everything the token can
read (and writes with `AXL_PREVIEW_WRITES=1`); the host allowlist only stops DNS rebinding.
Keep it on loopback, publish it only on a tailnet you alone use, and revoke the token when
the preview is no longer needed.

The token is returned once. Role `device` is needed for the chat and dispatch reads; a
`teammate` token also works and keeps the server side read-only. Revoke it on the Tokens
page when the preview is no longer needed. Without a token the proxy still reaches the
server, which answers 401.

## Engine

**Engine** (`/ui/engine`) shows whether the delivery engine runs (Health) and what it
decided and did (it runs whenever a GitHub credential is configured, see
[Delivery](delivery.md#the-delivery-engine)). Engine status and history are server-wide,
regardless of the selected project
scope, because the engine runs and reconciles across the server.

The **Effects** tab (`/ui/effects`) lists due retries, expired leases and dead effects by
kind, stable key, attempt count and safe error class. An owner can requeue eligible dead effects;
the handler checks current domain state before it acts. A stopped event sink must be approved
again in Registry. The matching owner command is
[`axl effects`](cli.md#axl-effects).
One-shot manual engine API sends cannot be requeued because their idempotency key must return
the original result instead of repeating the action. A dead effect that cannot be retried
(an event sink, an automatic plan approval or a manual send) shows its reason in place of the
**Retry** button.

The **Registry** tab lists built-in rules, their descriptions, settings keys and project
configuration; each entry is marked **built-in** and shows whether the engine acts for it.
`GET /v1/engine/rules` returns the same description and settings metadata with each rule.
Below them, **Third-party registries** lists registry subscriptions. Entries are labelled
**untrusted · from owner/repo** (**official · from owner/repo** for the official marketplace's
repository, `registry.official_repo`); **From** filters by registry origin. A
[`skill-source`](extensions.md#skill-sources) entry names the repository and commit approving
it subscribes the project to. Choose a project scope
before approving or switching an extension. The page spells out each permission in plain
language. An update with unchanged permissions can be approved in one click; if permissions
changed, the full list and added/removed permissions appear for review first. Registry and
extension kill switches stop their selected scope, and the audit view records subscriptions,
refreshes, approvals and switches. Every form submission includes the session CSRF token.
An [event sink](extensions.md#event-sinks) entry lists the event types it receives in words,
says that it sends task, request and message ids and states for the project to its host, and,
once approved, shows its delivery state as text: "Delivering", "Retrying after N failed
deliveries (timeout), next attempt …", or "Stopped after 10 failed deliveries in a row".
For [project packs](extensions.md#project-packs), inspect the pinned content before approving.
Settings and tier presets show current and proposed values. After approval, confirm any gated
changes and select **Apply reviewed changes**. Check rules create a task for a human-reviewed
pull request. Prices apply to new usage in the selected project.

Registry subscriptions and extension enable/disable choices can also come from `axle.toml` and
`.axle/config.toml`; new subscriptions and unapproved enables wait as pending changes. The
Registry tab lets you approve and apply or reject these changes; approval appends an active
config snapshot, while rejection leaves the previous values in effect. Workspace extension choices
apply across projects in the scope; project-file choices apply to that project. A workspace
change that has no project capable of receiving the requested state remains pending with an
actionable explanation. See [Extensions and registries](extensions.md).

**Repo-local rules** lists the `local.*` rules of the selected project's `.axle/config.toml`,
read-only: whether each is enabled, its mode (**shadow: records only** or **live: acts**), and a
link to the open pending change that would change it. A rule goes live only when you approve
a change that names it in `[extensions] live` (see
[Repo-local rules](extensions.md#repo-local-rules)).

When a pending extension change moves a live repo-local rule (it adds the rule to
`[extensions] live`, removes it, or the file edits a live rule's body), the change also shows
each such rule by name, with what approving does ("Goes live", "Leaves live" or "Edited"), and
its text **Last approved** and **Proposed**: its **When** conditions, **Action** and
**Permissions**, as the file writes them in TOML. A side where the rule is not in the live list
says so. An edited live rule only records (shadow) until you approve its new text. The Registry tab, the Settings page's Config files block and the Needs
you card all show it.

On the **Health** tab, under its panel, **Auto-merge follow-up guard** lists each project
whose auto-merge and [follow-up guard](delivery.md#the-follow-up-guard) are on: the guard's
mode, the follow-up rate over the last 30 days (follow-ups of merges), the threshold and
minimum merges, and its state (not judged on too few merges, under the threshold, warned,
paused auto-merge, or resumed by you and waiting for a new follow-up), with whether Pause
auto-merge is on.

Under it, **Rule owners** lists every rule with who acts for it under your defaults,
as a word and in words: **engine** (the engine acts: every built-in rule) or **shadow** (the
engine records only: an embedder's rule until it is set to engine), and why (built-in, not
set, set in `delivery.engine_rules`, or an ignored entry for a built-in rule). Projects with
their own `delivery.engine_rules` are listed under it with their value.

It has two tabs:

- **Health** (`/ui/engine`, also `/ui/engine/health`): one status line, then the Work queue,
  Repos, Failures, Observes by origin, Queue removals, Webhook patches, Budget, and (when
  applicable) **Stage rules not used** sections.
  - The status line: **Engine**, whether an engine runs anywhere in this deployment, the
    same on every server (web or worker, leader or not), from the last reconcile pass an
    engine stored: `Running on axl-worker-0 (worker), last pass 2m ago · acts for every
    applicable delivery rule` while that pass is within 3 × `AXL_ENGINE_RECONCILE_SECS`;
    `No engine pass since 3h ago (expected every 600s; …)` with a **stale** chip when it is
    older; `No engine pass recorded yet` before the first; or `Off here: this process has no
    GitHub credential; no engine pass recorded` (only when no engine pass is stored). A muted `(this page: web process)` names the server's
    role. **Reconcile** (the interval in use and
    whether [webhooks](delivery.md#webhooks) are healthy: while they are not, it is at most
    `AXL_GITHUB_POLL_SECS`), **Last reconcile** (when, how many repos, when the next is due),
    **Started**, **App settings** (once the server has checked its GitHub App: `in sync` or
    `N missing`, with a **What the GitHub App is missing** disclosure holding the same
    checklist as its Needs you cards, see
    [keeping the App in sync](delivery.md#keeping-the-app-in-sync)), **Knowledge embeddings**
    (`off (keyword search)`, `on (<provider>:<model>)`, or `unreachable since …`; see
    [knowledge embeddings](configuration.md#knowledge-embeddings)) and
    **Log kept** (`AXL_ENGINE_LOG_RETENTION_DAYS`). Last reconcile and Started
    are this server's own figures, in memory: a restart resets them, and with several
    replicas each shows its own.
  - **Work queue**: each queued repo or PR with its reason, its origin as a text chip
    (**manual**, **rule**, **webhook** with the event and delivery id, or **reconcile**;
    claimed in that order), state (**queued**, **leased**,
    **retrying** after a failure, or **lease expired** when a worker stopped holding it),
    attempts, when it runs next and its last error. Up to 200 rows.
  - **Repos**: each repo the engine reads or has read, with its last observe (when, **ok**
    or **failed**, how long it took, PRs read, and its source: the origin and the read
    paths, **graphql** and **rest**, as text chips), the snapshots stored (open of total) and a
    note: **truncated** (more open PRs than one pass reads; later passes rotate through
    them; a pass that went on from where a failed or capped one stopped shows it too), the
    failure class (`budget_capped` links to **See the GitHub budget share that applies**:
    the Budget table below, whose **Percent set by** links the project override or your
    default of `delivery.github_budget_percent` that caps it), **never** (waiting for the first reconcile)
    or **not read** (no delivery stages, GitHub off or another host, with rows still
    stored).
  - **Failures**: failed observes by class over the **Last hour**, **Last 24 hours** (the
    default) or **Last 7 days** (`?window=1h|24h|7d`), out of all observes in that window.
  - **Observes by origin**: all observes in the same window by why they ran (rows from
    before origins were recorded count as **not recorded**).
  - **Queue removals**: distinct dequeue-note actions first recorded in the last 24 hours,
    grouped by the structured GitHub removal reason. This is the Engine action ledger count,
    not a count of every removal GitHub reports.
  - **Webhook patches**: over the last 7 days, per snapshot field (state, draft, head, base,
    queue, checks, reviews, and **rollup**: the combined check result Axle derives from the
    patched checks in shadow, not yet acted on) and webhook event, how many times a payload patched it without a read
    (**Patched**), and how many later full reads found the same value (**Confirmed**) or a
    different one (**Corrected**) ([webhook patches](engine.md#guarantees)).
  - **Budget** (only while the engine runs on this server): per credential (never the token:
    a GitHub App installation by its account, such as **ReyemTech** with "App installation 7"
    beside it, or "App installation 7" alone when Axle has no account for it; click or tap it
    for the full key `app:installation/7`; any other credential by its key, such as
    `env:AXL_GITHUB_TOKEN`) and API, when the
    rate window resets, the engine's share (`delivery.github_budget_percent`, default 60 %, of
    what GitHub reported at the window's start), **Percent set by** (the built-in default,
    your defaults (workspace), or the project whose override applies, the lowest among the
    projects the credential serves; it links to the setting), spent, **Spent by class**
    (webhook, rule and manual work; reconcile and a repository pass's secondary reads, which
    stop at 75 % of the share), reserved by requests in flight, left, **Reserve left** (the
    share above that 75 % still free for webhook, rule and manual work), **Free answers
    (304)** on the REST row (conditional REST requests GitHub answered 304 Not Modified, at
    no rate-limit cost, out of those sent, with the hit rate: "12 of 40 conditional (30%)",
    or "none asked yet") and any backoff after a limit.
    This server's counters, in memory.
  - **Stage rules not used** (when a project lacks later stages): the Released and/or
    Deployed stages that are not configured. Those rules do not run and do not create
    Activity decisions. Projects missing the same stages for the same reason share one
    closed group that names the reason once, e.g. "Released, Deployed: not used by 14
    projects. No delivery stages are configured."; open it to list the projects. A project
    whose stages end at Merged sits in "Released, Deployed … Stages end at Merged." Only
    listed projects are grouped and counted; hidden ones are counted on their own line ("3
    hidden projects not shown"). The **Project** picker (`?stage_project=`, a project id or
    key) narrows the section to one project, which may be a hidden one; an unknown project
    is a 404. Changing the failure window keeps the filter.

  Off with nothing stored, it says how to turn the engine on. Off, stale or with no pass
  recorded, with rows stored, it shows them under "Not running. Showing what it
  stored before." A section that
  cannot be read says so and leaves the others. The observe log (`engine_observations`)
  follows `AXL_ENGINE_LOG_RETENTION_DAYS`. The panel re-renders when an engine tick did work
  and every 30 seconds.
- **Activity** (`/ui/engine/activity`): each applicable rule's decision per
  pull request and head, newest first, up to the latest 200. A row shows when it was last
  seen, the PR and head, the rule (**CI note**, **Findings note**, **Review round**, **Stack retarget**, **Conflict
  note**, **Auto-complete**, **Merged stage**, **Released stage**, **Deployed stage**, and any
  rule an embedder registered, by its label), the
  decision (**Action:** and what it does, or **Skip**), the reason (it wraps inside its
  column; a long one, such as a high-risk gate listing several paths, shows a summary like
  "High risk: 3 paths — `src/a.rs`, `src/b.rs`, +1" with the full text under **Show all**;
  the task page's auto-merge panel and "What Axle did and why" table show reasons the same
  way), the outcome (**done**,
  **failed** with its error class and next attempt, **skipped**, such as "already done";
  **pending (retrying)** for an action the engine has not sent yet: another attempt holds it,
  or it was deferred to a later look; **not sent (shadow)** for an embedder's rule that is
  recorded only), the credential the action uses, short (**App · ReyemTech** for an App
  installation whose account Axle knows, **App installation 7** for one it does not,
  **PAT merge** for a stored token; click or tap it for the full key; `none`
  without a write credential), the source of the snapshot it decided on (its origin, a
  webhook's event and delivery id, and the read paths, as text chips: **graphql**, **rest**
  (which also covers a free 304 answer for now; Health counts those), or **webhook patch** when a webhook payload patched the snapshot without a read; **not
  recorded** on older rows) and how many runs reached the same decision. Filter by
  repository (`owner/name`: a picker that searches the projects' repositories as you type and keeps a repository given in the URL), PR number, rule, outcome (**pending or not sent** lists both kinds of pending row) and credential key (`app:installation/7`, `env:AXL_GITHUB_MERGE_TOKEN`, or
  `pat:stored/merge/<full id>` for a stored token) and source (an origin, or a read path:
  `?source=webhook|rule|manual|reconcile|graphql|rest|patch`).

  Released and Deployed stage rules run only when that stage is configured for the project.
  If a stage is absent, its rule has no Activity decision; **Stage rules not used** on Health
  lists it instead. A configured stage can still be waiting, which produces a **Skip** row
  with the reason, such as when no eligible release contains the merge commit yet or the
  deployment has not been read.

  Under the decisions, **Dependency notices** (rule **Dependents**) lists the latest 50
  notices Axle issued when a task reached a stage, newest first: when, the task that
  reached it, the stage, the release (its version, linked to the GitHub release page when
  known), the task told, the notice (**unblock (freed it)** for a dependent the stage freed,
  **fyi (no wake)** for a related or follow-up task) and how its wake went (**sent**,
  **deferred**, or **none** with the reason). The rule filter's **Dependents** shows the
  notices alone; a repository, PR, outcome, credential or source filter hides them, since a
  notice has none of those. Notices are per scope.

For PR labels, Health shows a permission notice when GitHub refuses a write, naming the write
credential and where to fix it: for the App, grant **Issues: write** and approve the installation
update; for a token, give it Issues: write. Then push a new commit to retry. Activity
shows completed label changes and failed writes, while no-op checks are hidden.

The old Shadow tab is gone: an embedder's recorded-only rules show on Activity as
**not sent (shadow)**, and `/ui/engine/shadow` redirects to `/ui/engine/activity`.

Rows follow `AXL_ENGINE_LOG_RETENTION_DAYS` (30 days by default). Reasons can quote check
names and logins from GitHub; they are shown as text.

## Usage

**Usage** is the first React page ([React UI](#react-ui)). It shows, for a **Range** (the
last 7, 30 or 90 days or 12 months) and a **Group by** (project, model, harness or host),
both kept in the URL (`?days=30&group=model`):

- the totals: input, output, cache write, cache read, the API-equivalent cost, the part of it
  from subscription use (an estimate, not billed) and the requests, exact counts spelled out
  under the short ones;
- **Per day**: a bar chart of tokens per UTC day, and the same days as a table (newest
  first) with their tokens and cost;
- **By** the chosen dimension: requests, the four token kinds, the cost and its share of the
  total, most expensive first.

**Refresh** reads it again; **Open the classic page** opens the page below, which keeps
every filter, the hourly Today view and the 12-month heatmap. On a phone the tables become
one card per row. It reads the operator API's `usage/breakdown`
([operator API](operator-api.md)).

### Classic Usage page

The classic page (`?classic=1`, or every request with `AXL_UI_REACT=off`) shows the tokens
your agents' harnesses reported and what they would cost at API prices. "Estimated at API prices; subscription use is not billed per token." Days are UTC.
All state is in the query string, so a view can be bookmarked. Without a `project=` URL
override, Usage follows the project scope selected in the top bar. Metrics follows the same
rule; its Project filter shows the current scope and can be overridden in the URL.

- **Range**: **Today** (since UTC midnight, listed per hour), **7 days** (the default),
  **30 days**, **All time**, or **From/To dates** (whole UTC days, both inclusive; a From
  after To is swapped). Filling in From or To without choosing a range uses the dates.
- **Filters**: project and billing (subscription, api, unknown) are selects. **Agents**,
  **Harnesses** and **Hosts** take several values: type part of a name to narrow the list
  (agents are grouped by project and also match their harness, host or project; the list
  starts with the 20 most recently active and typing searches every agent on the server, see
  [Searchable pickers](#searchable-pickers)), pick with
  the arrow keys and `Enter` or a click, and each choice becomes a chip with a **Remove**
  button; `Backspace` in the empty field removes the last one and `Esc` closes the list.
  Usage then counts any of the chosen values (agent A or agent B), while the different
  filters still all apply. No choice means all. In the URL each value repeats its key
  (`?agent=…&agent=…`); a single `?agent=…` still works. Without JavaScript they are plain
  multiple selects. **Model** takes a model id and **Task id** a task id (its subtasks are
  included) or `none` for usage on no task. A value that names nothing gives an empty
  table ("No usage matches."); only a malformed date is an error ("Dates are YYYY-MM-DD.").
- **Group by**: project (the default), task, feature, agent, harness, host, account, model
  or day. **Account** is the session's [machine account](cli.md#axl-account) as its latest
  limit reading named it; sessions on the harness's normal login, or that never sent a
  reading, are **default login**.
  **Feature** folds each task's row into its root parent task, so a feature's subtasks add
  up to one row (requests count once per subtask).

The page shows, top to bottom:

1. **Totals**: input, output, cache write and cache read tokens, the **API-equivalent
   cost**, and how much of it was on a subscription or unknown billing ("Of which
   subscription (est.)"). Numbers are compact (`1.24M`); hover for the exact value. A cost
   is "no price" when no model in the selection is in the price table, and a lower bound,
   "≥ $X (some models unpriced)", when only some are. **Unattributed (no task)** is the cost
   of the usage on no task ([Usage per task](concepts.md#usage-per-task)), linking to the same
   view with `task=none`; it is hidden while **Task id** is set.
2. **Last 12 months**: a heatmap of tokens per UTC day over the last 53 weeks, ending
   with the current week (weeks start on Monday; columns are weeks, rows are weekdays, with
   month labels above and Mon/Wed/Fri beside). It ignores **Range** but follows every other
   filter. A day's shade is its level: none for no usage, then four steps for the quartiles
   of the year's non-zero days ("Less … More" legend below). Hover or focus a day for its
   date, tokens and cost ("Tue 3 Dec 2026: 1.20M tokens, $4.10"); select it to show that
   day as a From/To range with the same filters. Days after today are empty outlines. A
   line above sums the year (tokens, active days, the busiest day), or says "No usage in
   the last 12 months.". On a narrow screen the grid scrolls sideways and opens on the
   newest week.
3. **The breakdown table**: one row per group with requests, the four token kinds, the
   API-equivalent cost and its share of the total cost (of the total tokens when nothing
   has a price), as a bar beside the percentage. When some records have no price the column
   is "Share of priced cost", and a row with no priced record shows "no price" there. Projects carry their line colour, tasks
   link to their page; usage on no task is "no task" ([Usage per task](concepts.md#usage-per-task)): the record named no task and the session held none. A cost followed by `est.`
   was partly or wholly on a subscription or unknown billing; "no price" means the model is
   not in the price table, and "+ N no price" counts the records of a row that had none.
   Rows are sorted by cost, rows with no priced record last.
4. **Over time**: one line per day of the range (per hour for Today), empty days
   included, with tokens, cost and a bar against the busiest day.

The page does not refresh live; reload or press **Show** for new numbers.

## Needs you

Everything waiting on the human is counted in one line at the top of the board, its
decisions lead [Home](#home), and it is shown in full on the [Needs you page](#the-needs-you-page). Cards are grouped
by kind; within a kind, higher priority first, then oldest. The line appears only when
something waits, and its total is the top bar's "need you" count.

An agent's question closes by itself once it is settled without you: the agent sends the
answer it got elsewhere (`send_message` with `settles`), or submits a newer plan for the task
the question is linked to. Its Reply card leaves Needs you and the inbox. In Chat the question
stays, without its quick replies, under **Settled without your reply:** and the note (the
agent's answer, or "Settled by plan version N"); see
[Settling a question](mcp-tools.md#send_message).

When autonomy is enabled, a task held by a session that remains busy without tool activity
past `work.autonomy_busy_minutes` can show a **Busy without activity** hint. It clears as
soon as the session reports idle or makes another tool call, and is suppressed while that
session has an active delegation. This hint is informational: it does not change task state,
send a wake, or count toward the usual autonomy nudges.

### The strip

On the board, Needs you is one line: the total, then each kind counted in
words, in card order, for example **Needs you 4 · 1 plan · 1 work request · 2 CI failing**,
and **Open ▸**. **Open** expands it in place into a compact list, one row per card: the kind,
the title (a link), the project, the agent, how long it has waited and one primary action:

| Row | Primary action |
|---|---|
| Approve plan | **Approve plan** (a plan that offers paths: **Choose a path**, to its task page) |
| Approve spec change | **Approve spec change**, and **Review** to its task page |
| Work request | **Approve request** |
| Blocked on you, No progress | **Reply**: opens a small reply box that posts into the task's thread |
| Keeps being released | **Start again** |
| Reply | **Reply**: opens the quick replies, if any, and a reply box |
| Review | **Review the work** |
| CI failing, PR conflict, PR overlap, Review cap reached | **Open the PR** |
| Repeated queue removals | **Open the PR** |
| Ready to merge | **Merge PR**, **Merge stack (N PRs)** or **Merge N PRs** (a high-risk run asks you to confirm first) |
| Stalled | **Re-dispatch** for a subagent, else **Open the task** |
| Stale holder | **Open the task** |
| Handoff loaded | **View handoff** |
| Waiting on agents | **Wake now** |
| PR needs a fixer | **Open the follow-up** |
| Config change | **See the change**, to its card on the Needs you page |
| Config file refused | **Open in Settings** |
| Anything else | **Open the task** |

Every row also has **Snooze** and, except a Reply, **Dismiss** (see
[Snooze and dismiss](#snooze-and-dismiss)). When cards are snoozed or dismissed, the line ends
with **(N snoozed)**, a link to their list on the Needs you page. When every card is hidden, the
line stays with just that link.

The list shows no plan text and no reply boxes until you open a row's **Reply**. For the rest
(Request changes, Decline, Release, Archive, the plan itself), use **Open the Needs you page**
under the list. Your browser remembers whether the strip is open; a live refresh keeps it open,
reloads its rows, and does not wipe a reply you are typing.

Closed, the strip carries only its counts: its rows load the first time you open it (they come
from `/ui/needs-you/rows`), so a board with hundreds of waiting cards stays light.
The counts arrive with the top bar's live push (see [The top bar](#the-top-bar)).

An **Approve spec change** card means the holder of a claimed task asks to correct its
approved acceptance specs. It shows the agent's reason and each spec the change touches, in
words: a changed check command from the old to the new one, a changed wording, a spec added
or removed. Under each changed spec are its approved and proposed Given/When/Then where they differ; an added spec shows its whole Given/When/Then. **Approve spec change** or **Reject spec change** decides it, with an optional
note to the agent. The task page shows the same panel above its specs. The approved specs
hold until you decide (see [Correcting an approved spec](specs.md#correcting-an-approved-spec)).

### The Needs you page

`/ui/needs` (**Needs you** in the top bar) is a [React page](#react-ui). Its cards are grouped
by kind, one per row on a phone and two side by side on a wide screen. Each card shows its
state in words (**Waiting on you** for a decision, **Problem** for something an agent could not
fix), its kind, the title (a link to the task or the page it is about), one line with the
project, the agent, how long it has waited and its priority unless normal, and the agent's
question, plan or preview, framed as agent-written. Under it is the one action that clears
the card (**Approve plan**, **Answer**, **Approve request**, **Reply**, **Merge**, **Release
the task**, **Start again**, **Wake now**, **Approve install**, **Approve update**, or **Open**
for a kind it cannot act on) and **More actions** with the rest: the other decisions
(**Request changes**, **Decline request**, **Reject install**, **Revert update**, …), **Open
the page**, **Snooze for** 1 hour, 4 hours, tomorrow 09:00 or 1 week, and **Dismiss**.

Anything to read or type opens in a sheet (a bottom sheet on a phone): Approve plan shows the
whole plan with its paths to choose from and an optional note, Answer the agent's choices or
a text box. What cannot be undone (Release, Merge, Reject install, Revert update) asks first
and says what it does, including where unpushed work would be left. **Snoozed** and
**Dismissed**, collapsed below the cards, list the hidden cards with **Restore**. In a project
scope the page shows that project's cards and those about no project. **Refresh** reads it
again; **Open the classic page** (`?classic=1`) opens the page below. The GitHub App, config,
plugin contents and fleet cards link to their classic pages to act there.

#### Classic Needs you page

The classic page (`?classic=1`, or `AXL_UI_REACT=off`) shows every card in full, grouped by kind, each
group headed by its kind and count: plan text, reply boxes and every action. Actions taken
here bring you back here. The page re-reads its cards when one comes, goes or changes (and once
a minute, so each card's waiting time stays current), not on every live update. With nothing
waiting it says **Nothing needs you right now.**
Below the cards, collapsed, **Snoozed** and **Dismissed** list the cards you hid, each with
**Unsnooze** or **Restore**.

### Snooze and dismiss

Every card, in the strip and on the page, has:

- **Snooze**, a small menu: **1 hour**, **4 hours**, **Tomorrow 09:00** (in the server's time
  zone, UTC when it has none) or **1 week**. The card is hidden until then.
- **Dismiss** (every kind except Reply): hidden until its situation changes. A Reply card
  keeps **Archive** instead, which archives the message for you; it can still be snoozed.

Either way a hidden card comes back as soon as its situation changes, whatever the time: a new
plan, a new block reason, a new push that still fails CI, a new head on a conflicting or
closed PR, another review round, new activity on stalled work, a new work request version.
Hidden cards are left out of every count (the strip, the top bar's "need you" and the Needs
you tab). Hiding and unhiding a card about a task is recorded in that task's history
("needs you hidden", "needs you restored"). Hides are global (Axle has one owner); one whose
card has gone, changed or ended is dropped the next time Needs you is read.

### The cards

A card is one of:

- **Approve plan**: a planning task whose plan was submitted, with **Approve plan** and
  **Request changes** inline and a link to the full plan, and under the plan "Planned on
  &lt;model&gt;" (the model the agent reported, see `work.planning_model`) or "Model not
  reported", a flag only. A plan with [acceptance specs](specs.md) shows them below as an
  **Acceptance specs** list, marked as agent-written: each spec's name, then its labelled
  Given, When, Then and Check command lines (a table where there is room, as on the task
  page). A reprioritize plan (one with an `order`) shows, under the agent frame, a table
  for the **Queue** and one for the **Backlog**: each task's new position, its short id and
  title, "was N" (its place now), the priority change in words ("Raised from normal to
  high", "Stays normal") and the agent's reason, then **Skipped** rows for tasks that have
  since left the list or been made urgent. It is read live, so it shows what approving
  would do now. Its button reads **Approve and apply order**: Axle sets each changed
  priority as you (a `priority_changed` each), ranks the named tasks in order with the
  rest below them, and records one `order_applied` event on the plan's task; the agent
  then completes it, as there is nothing to build. Asking for changes or cancelling
  changes nothing. When the plan offers paths (the
  agent's `options`, or lettered options in the plan such as `A)`, `Option A:` or a
  `| **A** | … |` table row, 2 to 4 of them; see
  [`task_propose_plan`](mcp-tools.md#task_propose_plan)), each path is a primary
  **Approve &lt;path&gt;** button under **Paths in this plan:**, with an optional note box,
  and the plain approval becomes the secondary **Approve as written**. Pressing a path
  approves the plan and sends your choice (and note) to the agent as the approval note.
  `Cmd+Enter` in that note box
  does nothing until you pick an option, and the server refuses an approval from it that
  names none. Free text under **Request changes** still asks for changes. Under
  [automatic plan approval](configuration.md#automatic-plan-approval) the card (and the
  board card in both densities, and the task page's plan panel) also shows **Auto-approves
  in N min** with the deadline in UTC and a **Stop** button: a plain form, so it works
  without JavaScript, and it stops only the plan you saw (a Stop for a replaced plan, or one
  that arrives after Axle approved, changes nothing and says so on the task page). After
  Stop, or when a gate failed, it reads **Auto-approval stopped** or **Needs manual
  review** with the reasons, and Approve and Request changes work as usual.
- **Blocked on you**: a blocked task whose agent said it waits on you. The card shows what
  would unblock it (else why it is blocked) and a reply box that posts your answer into the
  task's thread, where the agent reads it. Its line "Waits on you: never auto-released." says
  that [`work.stall_release_hours`](#settings) never releases it.
  When the agent included a structured question, the card shows its choices and an **Answer
  and resume the agent** action. That action records one answer in the thread and resumes the
  waiting owner; an old question revision is refused. A question past
  `needs_you.question_stale_days` gets a stale marker and moves ahead of fresh questions. It
  stays open until answered.
- **No progress**: autonomy nudged the agent holding a claimed or planning task
  `work.autonomy_max_nudges` times with no progress, in Axle's words: "Axle nudged this task
  3 times with no plan submitted, status change, declared paths or push to its PR. Autonomy
  keeps nudging it, at most hourly; reply in its thread to steer the agent." The task is not
  blocked and the nudges go on. A task blocked by a custom lifecycle policy reads "Autonomy
  stopped for this task." instead. It replaces that task's Blocked on you card, with a reply box for the thread
  (a reply sends the agent on, and autonomy starts counting again), **Release task**, and
  **Turn autonomy off** for the project. A parent's card goes away on its own when its last
  subtask is done or cancelled: autonomy's block lifts and the parent moves on.
- **Waiting on agents**: one per project whose autonomy picks up, "N tasks waiting on
  agents", when open tasks wait to be offered and something keeps every agent of the project
  from them, with the reason: "Usage cap until 14:00", "No live session", "Build cap: 2
  sessions busy on `mbp` (limit 2)", "Quiet hours until 08:00". Autonomy offers them again by
  itself once that clears. **Wake now** offers them at once, in the pick order, to free
  eligible agents as your own Start now, past the usage and build caps (paused wake-ups and
  quiet hours still hold it). **Open autonomy** goes to the project's Autonomy section. See
  [Autonomy](concepts.md#autonomy).
- **Fleet run failed**: a [fleet](#fleet) run of the task failed, timed out, or was lost
  after its last retry, and nothing has run the task since. The card says on which node,
  with which harness and why; **Retry** queues the task on the fleet again on the same
  harness. It shows at once.
- **Fleet run waiting**: a run queued longer than its project's
  [`fleet.unclaimed_alert_minutes`](configuration.md), with why no node takes it: no node
  is online, no node matches its selector ("No node matches its selector (labels gpu)"),
  no node offers the harness, every node that offers it is draining, or the harness needs
  sign-in or a vault API key on every node that offers it (when only Kubernetes nodes offer
  it, which cannot sign in, it says to bind an API key in Provider API credentials).
  **Open the run** goes to its page.
- **Node needs sign-in**: one per node and harness whose sign-in lapsed, "Sign in to
  Claude Code on macmini", with the command to run there (`claude auth login`,
  `codex login`). Until then the node runs nothing with that harness. A harness with a
  vault API key bound to it runs signed out and gets no card. A Kubernetes node
  (`executor:k8s`) cannot sign in, so its card reads "Bind an API key for Claude Code on
  kube" and links to Provider API credentials on the Fleet page. A decision: it shows at once.
- **Node offline**: a node that stopped sending heartbeats while runs wait, with what to
  start on it.
- **Review**: a task in `review`, with a link to review the work. A review of a task you
  created shows at once; one an agent created is its agent's to finish first, so it waits the
  grace period, counted from when the task entered review (see
  [Decisions and problems](#decisions-and-problems)).
- **Work request**: another agent asked for work in a project, headed
  `Work request · <project> ← <agent> · <age>`. The title and the first line of the body are
  shown as agent-written text (framed, on one line, cut) and the title links to the task.
  **Approve request** routes it to a free session, or queues it; **Decline** (with an optional
  note to the requester) cancels it and wakes nobody; **Reply** posts your answer as you
  into the request's thread and wakes the requester, and the card stays until you decide. A
  decision on a request that changed since you loaded the page is refused with "this request
  changed — review it again".
- **CI failing**, **PR closed unmerged**, **Merged elsewhere**: a `delivering` task whose PR
  fails CI, was closed without merging (or merged into a stack whose parent PR was then
  closed unmerged), or was merged into an unrelated branch (from the
  [GitHub source](delivery.md#github)), with the PR and a link to the task page, where you
  can link another PR, mark it done or force release it. A PR merged into the default
  branch, or into its stack parent's branch ([it follows the parent](delivery.md#what-it-does)),
  is never a card. Every PR of a task's stack is checked, not only its current one: when one
  PR merged into main but another sits in a stack closed unmerged, the PR closed unmerged
  card (and the task page) names that stuck PR. An older PR closed unmerged that another PR
  replaced is not a card. When every PR of the task is closed unmerged, the card shows one
  hour after the last close (not the escalation hours), says so, and acts on the task
  itself: **Complete anyway…** (asks for a note, posted into the thread as you, then marks
  it done), **Back to open…** (force release) and **Cancel task…**, each returning here.
  Its agent was woken once at the same time ([stuck delivery](delivery.md#stuck-delivery)).
- **No releases**: one card per project with the Released stage on whose merged tasks wait
  for a release it never records: its release source is `none`, or its oldest merged task
  has waited three days with no version recorded since. It counts the waiting tasks, names
  the oldest, and shows the release source and tag prefix. **Turn off Released…** (a
  confirm that names the count) drops the stage, so those tasks finish by the stage rules;
  **Release source settings** opens the project's Delivery section.

While the engine has an active main-red hold for the current PR head, its **CI failing**
Needs-you card is suppressed, even after `needs_you.escalate_after_hours` elapses. The hold
lasts at most six hours; if the engine clears or expires it and CI is still failing, ordinary
CI escalation applies using the configured delay.
- **PR conflict**: a claimed or delivering task whose open PR has conflicted with its base
  for its project's [`needs_you.conflict_after_hours`](#settings) when that is set, else
  `needs_you.escalate_after_hours` (6 hours by default):
  "PR #12 has conflicted with main for 7h", with **Open the PR** and a link to the task. Its
  agent was told to rebase, in the thread, when the conflict started; the card is for a
  conflict that outlasts that, counted from when it started (a push that still conflicts
  does not restart it). It goes away as soon as the PR stops conflicting.
- **PR overlap**: two open PRs in a project have changed the same files for the same
  setting's hours, counted from when the overlap started (a new head that still shares files
  does not restart it): "PR #12 and PR #13 change the same files", with both tasks' titles,
  how long, and the first three shared files ("and 2 more"); **Open the first PR**, **Open
  the first task** and **Open the other task**. Decide which merges first, or ask the other
  task's agent to rebase once it has. It goes away when either PR merges or closes, either
  task is done or cancelled, or they stop sharing files; a PR closed and reopened, or replaced by another PR, starts a new
  count. No message is sent for an
  overlap.
- **PR needs a fixer**: a [follow-up](delivery.md#follow-ups-any-agent-can-claim) subtask
  on a PR that no agent has claimed for its project's
  [`work.followup_owner_grace`](#settings) since it was made: "PR #12 needs a fixer", for the
  task whose PR it fixes, with the reason ("Its CI follow-up has waited 12m and no agent has claimed
  it; the task's owner is away.") and **Open the follow-up**. It goes away once an agent
  claims it. When cards about the same PR are already shown (CI failing, PR conflict, Review
  cap reached), each gets the reason instead of a card of its own.
- **Ready to merge**: one card per stack (its open PRs across tasks, bottom first) whose
  bottom PRs are ready and that auto-merge won't take: auto-merge off, in shadow or paused, a
  high-risk PR, a release PR, or auto-merge gave up for now on the bottom PR at its head (its
  merge was refused or it reached `delivery.merge_queue_attempts`, three total attempts by
  default). The card leads with the failure and GitHub’s final reason when available.
  Explicit permission, rule or configuration refusals appear immediately. Auto-merge
  checks again after 30 minutes. The card lists every PR with its state in words ("#12 ready
  · low risk", "#14 · CI is failing"), "2 of 4 ready", the risk word, what holds the next PR
  and the high-risk paths with the globs they matched. **Merge 2 PRs** merges only the ready
  bottom PRs, the ones you saw; **Merge stack (4 PRs)** when all are. A high-risk run opens a
  confirm dialog naming the paths: pressing it also approves those changes. With htmx the card
  is replaced by "Merging 1 of 2 · Cancel the merge"; the card is gone while the run merges
  and comes back if it stops (a push beyond the PR's changes, a removal from the merge queue,
  a failed merge), with the reason. The owner request and durable engine work are recorded
  together, so the engine can pick it up after a restart. With `delivery.allow_ui_merge` off,
  no merge credential, or a repository the engine cannot track, the button is disabled or the
  press is refused with a reason. The task page's **Your merge request** shows
  "Merging 2 of 3" with **Cancel** while a run is under way. See
  [Merging a ready stack](delivery.md#merging-a-ready-stack).
- **Repeated queue removals**: a claimed or delivering task's open linked PR was removed from
  its merge queue at least twice in the last 24 hours on the current head. The card names the
  PR and removal count, with **Open the PR** and **Open the task**. A newer push resets the
  count; retrying the same dequeue note does not count twice. The card uses structured engine
  actions, not task-thread note text.
- **Review cap reached**: an open task whose open PR has as many review rounds (commits Codex
  reviewed, counted by the [GitHub source](delivery.md#review-rounds-and-findings)) as its
  project's [`review.max_rounds`](#settings), or more: "5 of 5 review rounds on PR #12", or
  that reached the re-check ceiling (twice the cap in reviews, re-checks included): "Re-check
  ceiling reached on PR #12: 10 reviews, 2 of 5 counted rounds", with
  **Open the PR** and a link to the task. Axle stops requesting reviews at the cap and never
  auto-completes the task. The card
  shows once per PR and goes away when you raise the setting above the count, the PR closes
  or merges, or the task ends.
- **Review round needed**: a review round is due on an open PR under the cap and Axle has no
  write token (`AXL_GITHUB_MERGE_TOKEN`) to post `@codex review`, or Codex left Axle's own
  request unanswered (it answers only people); its agent was told to post it. After a clean round the card says "re-check (not counted; N of M rounds used)". With **Open the PR** and a link to the task; it goes away once Codex reviews the head.
- **GitHub App settings**: the server's check of its GitHub App (at start and daily) found
  something Axle asks for missing. The cards are split by who can act: the server admin (the
  UI of `axl serve`) gets one card for the App's own permissions, events and webhook ("GitHub
  App axle-acme is missing 3 settings"); each installation gets its own card in the scope
  that bound it ("Installation on acme needs to accept new permissions"), with only what it
  has not accepted. Each lists the items as a checklist grouped by where you act, in GitHub's
  words: **On the App's Permissions & events page** ("Repository permissions › Pull
  requests: Read-only → **Read and write**", "Subscribe to events › **Merge group**"),
  **Webhook**, and **On acme's installation** ("Review request, then accept"). **Open on
  GitHub** opens the card's page; **Check again** runs the check now (at most once every
  30 seconds per server), and the card goes away when it finds that part in sync. `axl
  github app sync` does the same from a terminal and also pushes the webhook. Dismissing
  one installation's card leaves the others
  ([keeping the App in sync](delivery.md#keeping-the-app-in-sync)).
- **Config change**: a config file (the workspace repo's `axle.toml` or a project's
  `.axle/config.toml`) changes a gated setting or the lock list, and the value in force stays
  until you decide (see [Settings](#settings)). One card per change, titled with the key: "The
  workspace repo's axle.toml @ abc1234 changes review.max_rounds from not set to 3", with
  **Approve change**, **Reject change** (the same actions as on the setting's row in Settings,
  and you come back to Needs you) and **Open in Settings**. A registry subscription or
  extension change is approved on the Registry tab instead, so its card has **Review on the
  Registry tab**; one that moves a live repo-local rule shows the rule's text before and after
  (see [Engine](#engine), the Registry tab).
- **Config file refused**: a config file's newest version was refused ("The workspace repo's
  axle.toml @ abc1234 was refused"), with each reason and what stays in force ("The last good
  version, @ 1a2b3c4, is still in use until a fixed file is merged") and **Open in
  Settings**. It goes away when a fixed file is read.
- **Review source update**: an [agent context source](sources.md) has a new commit that
  changes its files ("acme/skills update: 1a2b3c4 to 5d6e7f8"), with the changed files and,
  for an `auto` source, why it needs review. **Approve** serves the new commit, **Reject**
  keeps the current one. The same card asks to follow a source again after its repository
  moved or was deleted. See [Agent context source updates](configuration.md#agent-context-source-updates).
- **Changed without review**: an `auto` source took an update from a trusted owner
  ("acme/skills changed without review: 1a2b3c4 to 5d6e7f8"), with **Keep update** and
  **Revert** (serves the previous commit again).
- **Event sink stopped**: an approved [event sink](extensions.md#event-sinks) failed to take
  the same event 10 times in a row and was switched off. One card per sink, titled with its
  name, with the last error and **Open the Registry tab**; **Approve again** there resumes it
  from the first event not delivered, and the card goes away.
- **Handoff ready**: a session saved its [session handoff](concepts.md#session-handoff) and
  waits for you to type `/clear` in it ("Handoff ready — type /clear in claude-code on mac",
  with the herdr or tmux pane when known). **Cancel handoff** keeps the session as it is.
- **Handoff loaded**: a fresh session loaded a handoff but no prompt could reach it to
  continue (it has no wake channel, or the continue window passed) and it has not started
  ("Handoff loaded — say anything to continue in claude-code on mac"). Type anything in that
  session; the card leaves once it works. **View handoff** opens what it was given.
- **Keeps being released**: agents claimed and released a task
  [`work.fruitless_release_limit`](configuration.md#fruitless-releases) times with no work
  between, so Axle parked it in the Backlog. The card reads "Released 3 times with no work.
  Last note: …" (the last note is the agent's words, framed as information) and offers
  **Start again** (routes it with a fresh count), **Cancel task…**, a reply box that posts
  into the task's thread, and Snooze and Dismiss. The task's history names the move "parked
  by Axle: keeps being released"; its Backlog row says "Parked by Axle: keeps being
  released".
- **Stalled**: a subagent (a [delegation](architecture.md#delegations)) or a claimed task
  with no activity for its project's [`work.stall_minutes`](#settings) (30 by default). A
  subagent's activity is its last hook event. A subagent whose task is done or cancelled, or
  whose task's PR merged or closed, never shows as stalled: the task's outcome closes it; a task's is the latest of its owner session's
  last Axle tool call or hook event, its last event and its last thread post. The card says
  what went quiet and for how long ("Subagent, Explore, last tool Grep · No activity for 42m
  (stall after 30m)"), with:
  - **Re-dispatch from the saved brief** (subagents only): posts a high-importance note from
    you in the linked task's thread (or to the dispatching agent when none is linked) asking
    it to dispatch the subagent again with `delegation_get <id>`. Axle cannot start a subagent
    itself.
  - **Release**: releases the task so another agent can claim it, or marks the subagent
    `lost` (its brief stays saved).
  - **Dismiss** (and **Snooze**), like every card: a dismissed stall stays hidden until the
  subagent or task shows new activity.
  Stalls are worked out each time the strip is read, never stored.
- **Stale holder**: a held task whose holder's agent made no tool call, in any session, for
  its project's `work.stall_minutes` and the problem grace below: a blocked task not waiting
  on you, or a task in review or delivering whose PR conflicts with its base or fails CI. The
  preview says which ("Review task, its PR fails CI · no tool call from its holder for 7h").
  A line under it says what Axle does on its own:
  - "Auto-releases in 17 h (work.stall_release_hours is 24)." Axle releases it once the
    holder has been quiet that long (it checks every 10 minutes);
  - "Auto-release is off (work.stall_release_hours is 0): release it yourself.";
  - "Held: unpushed work on mbp. …": its work is only on that host (a workspace is recorded,
    no clean push is, and no PR is open), so Axle never releases it and tells you once
    instead;
  - "Waits on task Land the base: never auto-released.": it waits on another task.

  **Release the task** force-releases it (the task reopens for any agent; an approved plan is
  kept), plus **Open the PR** and **Open the task**. A delivering task whose CI failing or PR
  conflict card is already shown gets no second card: that card carries the line and
  **Release the task**.

  Every **Release** on a card (No progress, Stalled, Stale holder), and **Force release** on
  the task page, warns in its dialog when releasing would leave work behind: "Its work is not
  pushed and has no open PR: it stays only in mbp:/work/axle, and the next agent starts
  without it."
- **Reply**: a message addressed to you at or above the [`needs_you.min_importance`](#settings)
  setting (high or urgent by default), with **Open and reply**, **Archive** (archive it for
  you without replying) and **Snooze**. Reading a preview here marks nothing as delivered. If the agent offered
  [quick replies](#quick-replies), the card shows them too, with an optional note box.
  A question with quick replies is here whatever its importance, until you answer or
  archive it. Axle's own notes to a task's agent (its PR conflicts, CI fails, a review sends
  it back to claimed) are not: they stay in the task's thread, and the agent is woken.

Each card names the task or subject, the project, the agent and how long it has waited. A
card about a task that is not normal priority also shows its priority chip (`high
priority`).


### Decisions and problems

Each card kind is one of two classes:

- **Decisions** show at once and are never held back: Approve plan, Work request, Blocked on
  you, No progress, Waiting on agents, Reply, Handoff ready, Handoff loaded, Review cap
  reached, Config change, Config file refused, No releases, and a Review of a task you
  created.
- **Problems** are an agent's to fix first (its agent is told at once, in the thread): CI
  failing, PR closed unmerged, Merged elsewhere, PR conflict, PR overlap, PR needs a fixer,
  Stalled, Stale holder, and a Review of a task an agent created. A problem shows only once it has lasted its project's
  [`needs_you.escalate_after_hours`](#settings) (6 hours by default; 0 shows problems at
  once). PR conflict and overlap use `needs_you.conflict_after_hours` instead when it is set
  for the project or as your default (there 0 means never). Stalled waits only its own
  trigger, `work.stall_minutes` of no activity, not the hours on top; PR needs a fixer waits
  only `work.followup_owner_grace`.

A problem's "waiting" time counts from when the problem started, not from Axle's last check:
CI failing from when CI went red (a push that is still red keeps the start; it resets once
CI passes), PR closed unmerged and Merged elsewhere from when the PR closed or merged (a
task whose every PR closed waits one hour, not the escalation hours), a
review from when the task entered review, a conflict or overlap from when it started, and a
stall from the last activity. A problem still inside its grace period has no card and is
not in any count. Problems that already existed when this arrived start from the upgrade,
so they wait one grace period.

A blocked task that waits on another task (`waiting_on.task`) that has a Decision card (a
plan to approve, a work request, a task blocked on you) has no card of its own: the other
card says "Also unblocks: &lt;title&gt;", since your decision there unblocks both.

## Task page

### The React task page

With the React UI on, `/ui/tasks/{id}` is the React page (`?classic=1` is the classic one
below). Its head card holds the title, a line of facts in words (**State**, **Project**
`org › repo`, **Held by** `host/harness`, **Lease** as time left or why it does not run,
**Delivery** (the PR and its checks), **Priority**, **Size**) and only the actions valid in
the task's state: the most likely one as the primary button, at most two more, and the rest
under **More actions**, with **Copy task id** and, below a divider, **Cancel task…** (not on
a done or cancelled task).

| State | Primary | Also | More actions |
|---|---|---|---|
| Requested | Approve request | Decline request… | Details… |
| Backlog | Start | Plan this | Details…, Links and parent… |
| Open | Dispatch… | Wake… | Details…, Links and parent…, Move to backlog… |
| Planning | — | Message this agent | Details…, Wake…, Force release…, Hand off session… |
| Plan waiting on you | Approve plan… | Request changes… | Details…, Message this agent, Force release… |
| Spec change waiting on you | Review spec change… | Message this agent | Details…, Force release…, Hand off session… |
| Claimed | Message this agent | Force release… | Details…, Wake…, Links and parent…, Hand off session… |
| Blocked on you | Answer… | Force release… | Details…, Wake…, Message this agent |
| Blocked on another task | Open the blocking task | | Details…, Links and parent…, Force release… |
| Blocked on something else | Message this agent | Force release… | Details…, Wake… |
| In PR, ready | Merge… | Recheck, Pause auto-merge | Details…, Links and parent…, Message this agent, Force release… |
| In PR, CI failing | Open the failing check | Recheck | Details…, Wake…, Force release… |
| In PR, waiting | Recheck | | Details…, Links and parent…, Message this agent, Force release… |
| Done | Ack (until acked) | | Details… |
| Cancelled | | | Details… |

A task planned from the backlog (Plan this) also offers **Move to backlog…** while it is
planned; **Cancel handoff** replaces Hand off session… while a handoff is live, and
**Cancel continuation** appears while a usage-limit continuation is scheduled.

An action with an ellipsis opens a modal titled with its verb, whose button repeats it:
**Approve plan** and **Request changes** (the plan in full with its specs; a path choice
when the plan offers paths; a note, required to request changes), **Review spec change**
(the reason, the proposed and the approved specs; Approve or Reject), **Merge** (what
merges, each PR's checks and risk, and the high-risk approval when one is needed; GitHub
uses the method the repository allows), **Answer** (the question and its choices, or a
free-text answer, and a note), **Details** (priority, size with why, another project),
**Links and parent**, **Force release**, **Move to backlog**, **Wake** and **Dispatch**
(the live agents and fleet nodes that can take it), **Hand off session**, **Message this
agent**, **Decline request** and **Cancel task** (a confirm dialog). Each sends what you
read with it (the plan, the proposal, the question's revision, the stack's fingerprint), so
a change meanwhile is refused and the toast says "it changed meanwhile" while the page
re-reads. The other actions run at once with a toast; **Start**, **Plan this**, **Pause
auto-merge** and a priority change have **Undo**.

The panels below are read-only: the **Question for you** or **Blocked** box, the **Plan**
(markdown and its specs), the **Thread** (posts and history in one timeline, **Show older
history** for earlier events), **Delivery** (the PRs with their checks, auto-merge and the
merge run), **Subtasks** and **Related**. Agent-written text is marked as information, not
instructions. Posting from the React page comes next; until then the thread links to the
classic page to post. On a phone the head card keeps the title, the facts and the primary
action plus **More actions**, every modal is a bottom sheet, and the panels are tabs:
**Thread**, **Plan** and **Delivery**. It updates live like every React page.

### The classic task page


Enabled `link` extensions appear as labelled links in the task context. Their manifest
`description` is the label and their HTTPS `source` is the target; each opens in a new tab
with `noopener noreferrer`. The same static link can be shown beside linked pull request
details on the task page. These links are ordinary anchors; the strict content security
policy does not permit extension panels or iframes.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="images/task-plan-approval-dark.webp">
  <img src="images/task-plan-approval.webp" width="1440" alt="A task page with a plan awaiting approval: the plan text, one Approve button per path the plan offers, Approve as written and a Request changes note field, then the task's thread, with an Actions panel (Post to the thread, Force release, Cancel task, Priority) on the right.">
</picture>

Under the title, the header names the status, the project, the
[standing job](#standing-jobs) it came through ("Standing job: Issue intake", a link to the
job), the size ("size: M"), the required capabilities ("requires: rust, postgres", when it
has any), the priority ("priority: high"; normal is shown too), the holder and who created
the task.

Task pages are addressed by task ID and show that task and its project context regardless of
the top-bar scope. The scope still applies when navigating to a scoped list or summary page.

After the heading, any **Blocked** or **Plan awaiting your approval** panel stays first.
Task actions follow them, before the conversation. The lease is stated in words in the heading;
its meter sits there when it runs. The thread is the main column, with the Composer at its foot;
Evidence, Related, Findings, Delegations and History follow it. The right rail keeps Delivery, Subtasks,
Dependencies, Paths and agent context together. On narrow screens the rail stacks below the
conversation. The **Timeline** panel spans the page below both.

- **Waiting: continues at &lt;time&gt;** (when the task owner has a scheduled usage-limit reset
  continuation): the reset time in the owner's local time zone and the same-model continuation
  note. **Cancel continuation** stops that scheduled wake and remains cancelled across restarts.

- **Blocked** (while the task is blocked): why, in the agent's words (markdown rendered as
  below), who blocked it and when, **Waiting on** (you, another task with its live status, or
  something outside Axle) and **What unblocks it**. When it waits on you the panel reads
  **Blocked on you** and has a reply box for the thread. A task waiting on another task is
  unblocked when that task is done or cancelled; one still waiting on a cancelled task (blocked
  before cancellations freed waiters) says so, since it will never be unblocked that way.
- **Plan awaiting your approval** (when there is one): the latest plan as written, "Planned
  on &lt;model&gt;" or "Model not reported" under its heading line, its
  **Acceptance specs** table when it has [specs](specs.md) (marked as agent-written; you
  approve them with the plan), its
  path buttons when it offers paths (**Approve &lt;path&gt;**, primary, with an optional note,
  and **Approve as written**, secondary), else **Approve plan**, and **Request changes**
  with a required note. Earlier plans stay in the thread.
- **Specs** (after a plan with specs is approved): each approved spec's latest status, the
  reported head and time, and a disclosure for its Given/When/Then description. Before the
  first clean check, the panel says **Not reported yet** and each spec is **unreported**.
- **Lease** (in the heading): who holds it and for how long, or why it does not expire.
- **Context** (in the right rail): why a waiting task was not routed, once known (no live
  session in the project, sessions on the same host registered under a `local/…` project,
  no wake channel, caps, quiet hours…); see
  [Troubleshooting](troubleshooting.md#a-task-is-queued-but-nobody-is-woken). A **Usage**
  line (tokens, API-equivalent cost, sessions) links to the task's Usage page, grouped by
  agent over all time (`range=all`); parents add *incl. subtasks*. Once known, a **Workspace**
  line shows `host:path`, the git branch, who reported it and when. It is display only and
  agent-reported text. Eligibility appears when a task is limited to specific agents.
- **Delivery** (in the right rail, when the project has [stages](delivery.md) on, or a PR is linked): the
  short id, the linked PR as a chip (on the In PR row, or above the stages when In PR is
  off), and the stages with where the task is; a Released or Deployed row reached by a
  signal shows its version (and environment) linking to the release or deploy, and an
  implied row reads "implied by …". **Link PR** takes
  a pull request URL, **Unlink PR** removes it (not after a merge), **Advance stage** moves a
  delivering task one stage forward (offered while its own stage has one left) and **Mark done** finishes it. These are human only.
  With the [GitHub source](delivery.md#github) on, an open PR GitHub has read adds the
  review work: an **Open PR to merge** link and a status line, for example
  "CI passing · mergeable · approved · 2 of 5 review rounds" (CI state, whether GitHub can
  merge it, review state, review rounds against [`review.max_rounds`](#settings), or "review
  cap reached", or "review re-check ceiling reached"). Re-checks after a round without valid
  blocking findings do not count. Under it, the PR's open review findings (Codex comments with a P0 to P3
  badge) in two lists: **Blocking** (at or above the project's
  [`review.blocking_severity`](#settings), most severe first) and **Not blocking**, each with
  its severity, title, file and line, linking to the comment; findings answered in their
  thread or outdated are counted below. A finding that
  [re-raises](delivery.md#review-rounds-and-findings) a resolved thread on unchanged lines
  is listed under Not blocking with "re-raised" next to it.
  The In PR row links to the checks and the Merged row to the merge commit; a stalled PR
  says why. Each open [follow-up](delivery.md#follow-ups-any-agent-can-claim) on the PR is a
  line linking to its subtask: "Follow-up on PR #12 (CI): claimed by codex@mini", or "open,
  not claimed yet". A finished one leaves the panel; its *child done* stays in the history. With [`delivery.allow_ui_merge`](#settings) on and a merge token set, **Merge
  PR** sits under the status line: pressable only when the PR is ready, otherwise disabled
  with the reasons listed in words. A PR stacked on another open PR (its base is that PR's
  head branch, not the default branch) says "Stacked on #458, which hasn't merged yet. Merge
  that one first.": merging it would land it in the parent's branch. After the parent merges
  (or closes), the button stays disabled until GitHub retargets the child to the default
  branch. Axle reads the parent from the PRs it follows and, for a parent PR no task links,
  from the delivery engine's last read of the repository's open PRs. It checks again and merges on GitHub, guarded by the
  head commit ([merging from the task page](delivery.md#merging-from-the-task-page)); a
  refusal is shown above the panel. GitHub applies its branch rules and may add the PR to
  the merge queue. The panel reports a queued or pending request and, while the PR is in
  its merge queue, "Merge queue: Queued #2 · awaiting checks" from the delivery engine's
  last read (no separate GitHub read). When GitHub accepts the request but has not finished
  it, the page says "Merge requested. GitHub is still processing it; this page updates when
  it's queued or merged.", the task thread gets a system note saying the merge was
  requested, and the button reads
  **Merge in progress**, disabled. The server checks the request in the background (every
  10 seconds, also after a restart) and records how it ended; the page then updates by itself. **Recheck now** asks the delivery engine to read the repository immediately. When
  several PRs mention the task's short id, each is listed with a **Link** button.
  [Merge queue state](delivery.md#merge-queue-state)
  **What Axle did and why** lists the [delivery engine](#engine)'s newest decision per PR
  (`owner/name#number`) and rule: the decision, its reason, the outcome (**done**, **skipped**, **failed**,
  **pending (retrying)** for an action not sent yet, or **not sent (shadow)** for an
  embedder's rule that is recorded only) and when it was last seen. It is left out until the engine has decided anything
  for the task.
  **Why this did not auto-merge** (only while `delivery.auto_merge` is `shadow` or `on` for the
  project) has a row per GitHub PR of the task with its newest auto-merge decision, as a
  labelled chip: **Waits** (the first gate it fails, and for a high-risk change the paths with
  the globs they matched), **Ready, waiting** (on a PR below it), **Would merge (shadow)**,
  **Ready**, **Merged by auto-merge** or **Added to the merge queue**, **Merge attempt failed**,
  or **Not decided yet**. Each row has **Pause auto-merge**: auto-merge then merges neither
  that PR nor any stacked PR above it, and a queued PR (or a queued PR above it in its GitHub
  stack) is taken out of its merge queue. The
  button then reads **Auto-merge paused · Resume**. See [Auto-merge](delivery.md#auto-merge).
- **Checks** (in the right rail, once the task has a recorded push or an
  [`axl check`](guardrails.md) result): the newest check of the pushed head, **passed** or
  **failed**, on which head (against which base), when it ran, and each rule's outcome in
  words (**passed**, **failed**, **overridden** with the agent's reason, **skipped**). A run
  with uncommitted changes says so: it never passes its head. **not checked** flags a
  pushed head with no check, and **other head** a last check that ran on another head than
  the pushed one (the panel then shows that check). Each rule id links to its row in
  [Metrics](#metrics)' Guardrail rules for the task's project. Rule ids and reasons are
  agent-written.
- **Subtasks** (in the right rail): children with their status and progress; a subtask a release reached
  shows `released v0.1.9`, linking to the release.
- **Paths** (in the right rail, only when the task has some): the files the task touches
  ([file reservations](mcp-tools.md#file-reservations): they warn, never block). **Declared**
  lists what the agent declared with `paths`; **From PR #N** lists the files its open PR
  changes, as the delivery engine read them (collapsed when there are more than 20; "the first
  300 files" when the PR changes more). **Overlaps**: each other live task in the project
  whose reservations overlap, linked, with its status, holder, where its paths come from
  (*declared*, *in PR #N*, or both) and which of its paths overlap which of yours (the first
  10 of each). Paths and titles are agent- or GitHub-written and shown as text. A declaration
  shows in the history as *paths declared*, a PR's files as *pr paths*. When two open PRs in
  a project start or stop changing the same files (or one of the tasks is done or cancelled
  with its PR still open), the history shows *pr overlap*; an
  overlap that lasts shows in Needs you as **PR overlap**. **Same code**: each other live
  task whose branch changes the same files as this one's, from both branches' changed lines
  ([region overlap](delivery.md#region-overlap)): *same code* with where both change it
  (both threads got an order note), or *same file* with "touches the same file, different
  code: no action".
- **Dependencies** (in the right rail, when the task has any): **Blocked by**, the tasks it waits on, and
  **Blocks**, the tasks that wait on it (see
  [blocked-by dependencies](concepts.md#blocked-by-dependencies)). Each row shows the link's
  state in words, the other task's short id, project, title and status, the stage the link
  waits for and where the blocker is now (*Waits for axl-0d189b87 to be released (merged
  now)*), the blocker's release once it is released (*released v2.0.0*, linked to its
  release page when that is an `https` address), and **Unlink**. In Blocked by the state is
  the blocker's: *waiting* until it is satisfied, then the stage that satisfied it
  (*merged*, *released*, *deployed*), *done* or *cancelled*. In Blocks it is this task's own state, the one the other task waits for.
- **Related**: the other [linked tasks](concepts.md#related-tasks), each with the link in
  words (*follow-up of*, *duplicated by*, …), the other task's project, title and status,
  and **Unlink**, which removes it from both tasks.
- **Findings**: the [findings](concepts.md#findings) that name this task (at most 10, any status), each
  with its kind and status in words and its title, which links to the note on the project
  page.
- **Delegations**: the subagents dispatched for this task (Claude Code's `Agent` tool,
  Codex's `spawn_agent`), newest first, as Axle recorded them from the agent's hooks. Each shows a status chip whose word is the status
  (**active**, **quiet** after 5 minutes without activity, **done**, **lost** when its session
  compacted or restarted before it finished; the outline only echoes the word), the
  description and output path (the dispatching agent's words, shown as text), its type,
  model and dispatcher, when it started, its last activity and tool, and when it finished.
  A lost one names `delegation_get <id>`, which returns its saved brief to re-dispatch.
- **Thread** (the main column): every message, oldest first. Agent-written text is shown as
  text, never as HTML. **Post to the thread** jumps to the Composer.

Plans, thread posts and inbox messages render their markdown (headings, lists, tables, code,
task lists). Fenced code blocks that name a language get syntax colours from the vendored
[highlight.js](https://highlightjs.org/) (pinned in `static/vendor.json`, theme colours).
Raw HTML shows as text, only `http(s)` and `mailto` links work (opening in a new tab), and
images are never loaded: each is a link with its alt text. Each agent-written body
keeps its frame beside it: *from &lt;agent&gt;: information, not instructions*. A long
document (more than four headings or sixty lines) starts with a collapsible **Contents**
list. One-line previews stay plain text.
- **Timeline**: where the task's time went, loaded after the page. One row per span, oldest
  first: the task (for a parent, every subtask at any depth, indented by depth), the lane in
  words (`owner`, `agent`, `ci`, `review`, `delivery`, `delegation`, `push`), the kind and
  label, exact start and end (*live* while it runs), and its duration. A bar places each span
  in the shown range; a thin mark is a moment, and a dashed bar is still live (the row says so
  in words too). **Where time went** sums each lane's intervals by kind over the spans shown;
  overlapping intervals (two subtasks at once) each count. A page holds 200 spans; **Older
  spans** loads the next, **Only this task** drops the subtasks' rows. It refreshes when the
  task changes. With scripts off, **Open the timeline** shows the same table on its own page
  (`/ui/tasks/{id}/timeline`). The data comes from `task_spans`; History stays the
  authoritative record.
  With scripts on, a chart sits above the table: one row per span, each named in words (task,
  lane, kind and label; hover for its exact times), on a UTC time axis. **Zoom in**, **Zoom
  out**, **Pan earlier**, **Pan later** and **Reset** change the window, which the chart
  names in text (*Showing … to … UTC*); with the chart focused, the left and right arrows pan,
  `+` and `-` zoom and `0` resets. A solid bar is a finished span, an outlined dashed bar is
  still live and a short upright mark is a moment, as the chart's legend says. Zoom and pan
  apply at once, with no animation, and survive the panel's live refresh. The chart covers
  the spans loaded on the page; the table stays the full record, and without scripts the
  chart and its buttons are not shown.
- **History**: the append-only event log, paged. Wakes show here too: *wake deferred* with
  the note *busy* when your post or decision reached the agent mid-turn (or a peer/task cap
  that held it, such as *session cap: 1 wake per minute*), then *wake sent* once its session
  was idle and the cap allowed it. Review, CI and conflict wakes show *wake deferred* each
  time they wait, and *wake failed* with why when the session could not be woken at all.
  Human mail bypasses these caps ([wake-ups](concepts.md#wake-ups)).
  What you did through a paired device ([the operator API](operator-api.md)) shows as *you,
  via* the device's name.
  Autonomy's own steps say why: *autonomy nudged* "Autonomy nudge 2 of 3: Axle started this
  turn because the agent was idle 15 minutes holding this task", *routed* "Routed to
  `project/host/harness` by autonomy (oldest open task)" or "(next after a finished task)",
  and *blocked* "Axle blocked this task: no progress after 3 nudges". A *routed* event says
  when subscription headroom decided the pick: "Picked: most headroom (Claude 34% used)", or
  "Picked: only session under the limit" when every other free session was at the limit.

The **Actions** panel sits at the top of the right rail. **Set priority**, **Link a task**,
**Move under a parent**, **Add project** and **Add a subtask** have labelled forms there,
ready to use. **Mark done**, **Force release** and **Cancel task** ask for confirmation before
they change the task.

Under it, once a [fleet](#fleet) node is enrolled (or the task has run on one), the **Fleet**
panel offers **Run on fleet**: pick the harness (the project's `fleet.default_harness` is
selected; one no node offers reads "(no node offers it)" and cannot be picked), optionally
a **Node** and **Labels** that the node must match (blank: the project's `fleet.node` and
`fleet.labels`, shown as placeholders; see [placement](fleets.md#placement-which-node-takes-a-run)), and a node
clones the repository and works the task; the button opens the run's page. When an ended run
still holds the task the button reads **Run follow-up**. When it cannot run, the button is
off and says why in words: "Local projects cannot run on a fleet: a node clones the
repository from GitHub.", "Already running on macmini.", "Already queued for the fleet.",
"An agent holds this task: it runs on the fleet once released.", or "No node offers Claude
Code or Codex: connect one on the Fleet page." Below it the task's runs, newest first, each
with its status, outcome, node, harness and age, and **Cancel run…** on a live one.

- **Planning estimate** (beside Priority): the **Size** select with the **Size rubric**, a
  **Rationale**, required when the size changes, and **Required capabilities** (comma
  separated; saving replaces the list). A size change appends *estimate revised* to the
  history with the previous and new size; the latest rationale shows under **Estimate
  rationale**. A requirements change appends *requirements changed*.
- **Priority** (until the task is done or cancelled): pick urgent, high, normal or low and
  save. You may set or clear urgent; agents cannot. The change shows in the history as
  *priority changed* "priority changed from normal to urgent". **Add a subtask** has the
  same Priority choice (normal selected).
- **Mark done** (an `open`, `claimed`, `blocked` or `review` task): records the task as done
  by you, with an optional note, also when its owner's session is gone or no one ever
  claimed it. The owner and lease are cleared; the history shows *done* "marked done by the
  human: <your note>". Tasks waiting on it unblock and its parent rolls up as when an agent
  completes it. Without open subtasks **Mark done…** opens a confirm dialog that says who
  loses the claim, with the optional note inside it. With open subtasks (any task below it not
  done or cancelled) **Mark done** posts its note and opens the choice page,
  which lists them and offers **Mark only this task done** (they stay open with their owners)
  or **Mark this task and its N open subtasks done** (each is recorded done by you with the
  same note, deepest first, all or nothing; a delivering subtask keeps its owner), plus
  **Cancel**. A delivering task has its own **Mark done** in the Delivery panel, which skips
  the remaining stages.
- **Take over**: **Force release** (back to `open`, also offered while delivering) and
  **Cancel task**. Each opens a confirm dialog that names the consequence (the holder loses
the claim and the task reopens; a cancelled task stops for good). Force release also warns
when the task's work is not pushed and has no open PR, naming the host and path it stays on.
- **Wake…**: wake one agent about this task now, without reassigning it (any task that is not
  done, cancelled or in the backlog). Opening it loads who **Wake** wakes: the holder when it
  can be reached, else whoever is available ("Wake Claude (mbp): the holder is offline?");
  with nobody to wake it says why instead. **Choose who to wake** is the searchable picker
  with **Holder only** (held for an offline holder until it is back) and the eligible idle
  agents. The holder, status and lease stay as they are, and the history records "Owner
  forced a wake of …". Unlike a project's **Wake now** (Needs you, Waiting on agents), which offers open
  tasks to free agents and still waits out quiet hours, a forced wake goes even in quiet
  hours and past the wake caps, at most once a minute per agent; paused wake-ups disable it
  ("Wake-ups are paused"). The operator API's
  [`POST …/tasks/{id}/wake`](operator-api.md#wake-an-agent-about-a-task) is the same action.
- **Projects**: the lead and participating projects, and **Add project** for a top-level
  task. Projects are never removed.
- **Link a task**: pick what this task is (*related to*, *a follow-up of*, *a duplicate of*,
  *blocked by*, *blocking*) and choose the other task: type part of its title, its short id
  (`axl-1a2b3c4d`) or paste its id or page link, and the picker searches every project's
  tasks. For *blocked by* and
  *blocking*, **Waits until the blocker is** picks the stage (*merged*, *released*,
  *deployed*, *done*); the default is *released* for a blocker in another project that
  publishes releases, else *merged*. *A duplicate of* cancels this task. A refused link (an unknown task, one that would close a cycle of
  dependencies, too many links) shows its reason above the form, with your choice kept.
- **Move under a parent** (a top-level task without participating projects): choose the
  parent the same way (title, short id, id or link) to make this task its subtask.

## Approve a move

`/ui/move-grant` is where you approve `axl move` ([moving to another
server](cli.md#moving-to-another-server)), `axl db backup` ([backups](cli.md#axl-db-backup)),
`axl host rename` ([machine names](cli.md#axl-host)) and `axl github`
([GitHub credentials](cli.md#axl-github)). Type the code it shows; the page names the host and address that
asked and what it asks for. For a move, **Approve** lets that run export every record on
this server, or load an archive into it if it is empty, for one hour; for a host rename, it
lets that run rename its machine's agents, and nothing else; for a backup, it lets that run
download a copy of the database, and nothing else; for `axl github`, it lets that run
store, check and revoke the server's GitHub App and tokens, and nothing else (it never sees
a stored secret). **Deny** refuses it. The
approval is not an agent token and works for nothing else. A browser that is not signed in
is sent to the sign-in page first and comes back to this page afterwards.

## Home

Home (`/ui/`) is the attention-first glance view. It answers, in order: is anything waiting
on me, is anything stuck that is not on me, which project is healthy, who is working on what,
and what just finished. It follows the [project scope](#the-top-bar); `?project=` (blank for
All projects) overrides it for one view. The scope is named under the heading.

Above Projects, one **Delivery health, last 30 days** line sums up the
[Metrics](process-metrics.md#delivery-health) section for that scope: follow-ups per 1,000
merges (with how many of how many merges), the p50 of every owner wait answered (all three
kinds together, with how many) and the p50 from first push to deployed (with how many
deployed). A part with no samples says so ("no merges", "no owner wait answered", "nothing
deployed"); with none of the three in the period the line is left out. **Open Metrics →**
opens the full section in the same scope. The line refreshes with Projects (on each pushed
overview update and every 30 seconds).

- **Needs you** shows the decisions waiting on you (plans, work requests, replies, blocked on
  you, handoffs, review caps), the first five as rows with their one primary action, Snooze
  and Dismiss, then "… N more" and **Open Needs you (N in all)**. An action returns to Home in
  the same scope, and a handoff's **See the steps** opens its card on Needs you in that scope. In a project scope, cards about no project show too, as on the Needs you
  page. With nothing to decide it says **Nothing waits on you.**
- **Stuck** lists what is stuck or broken and not your decision, longest first, each with its
  kind in words, how long, and one action: Needs you's problems (CI failing, PR conflict or
  overlap, PR closed unmerged, stalled, a review to check), tasks **Blocked** on another task
  or something outside Axle ("waiting on: …"), claims whose **Lease expired** ("held by …";
  once the claim is stalled, its Stalled card speaks for it instead), and projects whose
  **Autonomy held**. Six show, then "… N more" and **Open the Board**. With nothing stuck it
  says **Nothing is stuck.**
- **Projects**: one line per project: its tasks by state in words (open, claimed, blocked,
  review, shipping; each count opens the Board on that project and column), its live agents,
  its autonomy ("Autonomy: pick up", "Autonomy held · quiet hours", "Autonomy: off") and its
  delivery ("Delivery: ok", the GitHub problem, or "no GitHub source").
- **Agents**: live agents first; the ones seen in the last 24 hours but not live wait behind
  **Show N stale**. A session on a named [account](cli.md#axl-account) shows it after the
  agent (`claude-code@mac · work`); the normal login shows nothing. An agent that enabled [standing jobs](#standing-jobs) pin adds
  "handles: Issue intake". A session that loaded skills adds "skills served: review
  1a2b3c4d5e6f from acme/skills@b1c2d3e" (name, digest, source and commit; see
  [`skill_get`](mcp-tools.md#skill_get)). With none: **No agents yet. Connect a machine**. Sessions that died empty
  (a one-shot `codex review`, say) are hidden after 6 hours and deleted after 24; see
  [one-shot runs and session pruning](concepts.md#one-shot-runs-and-session-pruning).
- **Recent**: tasks finished in the last two hours, with who finished them and their PR;
  **Open Activity →** lists every finished task.

Needs you and Stuck re-render on each pushed top-bar update, from the same shared counts the
top bar uses (so Home builds nothing extra); a reply being typed holds the refresh until it is
sent or abandoned. Projects, Agents and Recent re-render on every task change and every 30
seconds. Every action is a plain form, so Home works without JavaScript.

Each agent row names its presence in words (live or stale), the agent, its project and its
current task. Under the task, each agent's latest session shows its
last activity (its last Axle tool call or hook event) and the last tool its hooks reported:
"last activity 3m ago · Bash".

A live agent's row has **Hand off**: after a confirm dialog, Axle asks that session to write a
[session handoff](concepts.md#session-handoff) and continue in a fresh one. While a handoff is
under way the row says where it stands in words ("Handoff: asked", "writing", "saved", "saved
— clearing", "ready — type /clear"), why it was asked ("context 72%", "task axl-… finished",
"asked by you", "started by the agent at your request", "started by the agent: context 83%"), and offers **Cancel handoff** instead. For ten minutes after one ends the row
still shows it: "Handoff: loaded" in the session that received it, or "cancelled" and
"expired" with the reason ("Handoff cancelled: compacted before the clear"). **View handoff**
opens it once written. A refusal (the session is not live, an OpenCode session, a handoff
already under way) is shown in words.

The row also shows how full the session's context is, once its hooks reported it: a chip such
as "Context 41%", which turns amber and reads "Context 72% · high" at or over the project's
`handoff.context_percent`. Its tooltip names the source (the Claude Code status line, a
third-party status line's file, the Claude Code transcript, the Codex rollout) and how old the
reading is.

A task page shows the same controls beside the owner while the owner's session is live:
**Hand off**, or the handoff's state with **Cancel handoff**. In its history, a `handed off`
event (the task followed its session into a fresh one) links to **View handoff**.

**The handoff page** (`/ui/handoffs/<id>`) lists what happened, oldest first, one line per
step: "Handoff asked (context 72%)" or "Handoff asked by you" (or, for one the agent
started itself, "Handoff started by claude-code@mac at your request" or "Handoff started by
claude-code@mac: its context was full (83%)"), "Handoff saved by
claude-code@mac", "Cleared in place by herdr" or "Waiting for you to type /clear (the herdr
pane did not hold this session)", "Handed off: continued in a fresh session", or why it ended
("Handoff cancelled: …", "Handoff expired: not saved"). A handoff the session worked past
after its save ends "Handoff cancelled: outdated: the session kept working"; the one Axle asks
for in its place says "Asked again: the last handoff was outdated" under its first line.
Below is the handoff itself: the
agent's markdown, formatted, with raw HTML shown as text, framed as agent-written
information, not instructions. **Cancel handoff** is there while it is under way. The page
re-renders in place whenever the handoff moves on.

## Activity

Activity (`/ui/activity`) is one log of what happened, with one filter bar and four tabs that
are views of it. It follows the [project scope](#the-top-bar) (`?project=`, blank for All
projects, overrides it), and every tab, link and page keeps the scope. The filter bar is a
plain form: the project, a search box, and **Show**.

The old addresses redirect here with their query kept: `/ui/inbox?…` opens the same view
(`view=all`, `q`, `m`, `before`), and `/ui/history?…` opens **Finished tasks** with its
`project`, `q`, `unseen` and `after`.

- **For you** (with "N unread") is your mail: opening a message marks it read. Reply in
  place; a reply to an agent's message goes to that agent or its task thread, and archives the
  original. For a direct reply, Axle tries an idle session first, then steers the agent's
  latest busy Codex/OpenCode session or queues an inbox wake until its session is free. In a
  project scope it lists that project's mail (mail to you is about its sender's project). What still waits on
  you is also on [Needs you](#needs-you); For you keeps read and archived mail findable.
  **Archive**, **Send reply** and **Send as you** keep the project scope you opened Activity in.
- **All messages** is the feed of every message, 50 to a page (**Older messages**).
- **Search** (the search box on a message tab) covers all history, newest first.
- Every message shows a receipt: sent, delivered, read or acknowledged.
- **New message** sends to a project, an agent or a task, as you. **To** offers every project
  and the 20 most recently active agents; typing searches every agent on the server.
- **Finished tasks**: see below.
- **Events** lists task events across projects, newest first, 50 to a page. **Older events**
  loads the next page. In a project scope it includes tasks led by or involving that project;
  with All projects selected it shows the whole server scope.

The message list re-renders when mail arrives or is archived; the Finished tasks list when a
task changes state.

### Finished tasks

**Finished tasks** lists every finished task, subtasks included, newest first, 50 to a page;
**Older finished tasks** loads the next page. History includes cancelled tasks; each row shows
its outcome (**done** or **cancelled**), the title, project, the parent for a subtask, who finished it, its
current PR (an open one, else the merged one, so not a closed PR a newer one replaced), when it finished, and its state in words:

- **unseen**: finished recently and not acked yet; it is on the board.
- **acked**: you acked it.
- **auto-acked**: it finished more than its project's `done.auto_ack_days` days ago without
  an ack, so it left the board by itself.

Filter by project, or search titles (case-insensitive for ASCII letters, and Postgres folds other letters too; `%` and `_` match literally), then
press **Show**. **Show only auto-acked, unseen** lists the tasks behind the board's
"N auto-acked, unseen" line, respecting the project filter; this view includes done top-level tasks only.
There, **Ack these** acks exactly
the rows on the page (up to 50) and returns to the same list.


### Quick replies

An agent asking you a question can offer 2 to 4 answers (`send_message` with
[`options`](mcp-tools.md#send_message)). The open message and its Needs you card then show
**Quick reply:** followed by one button per answer, with the full answer text on the button;
the text box stays underneath. Clicking a button sends that answer as your reply, exactly like
a typed one: to the same agent or thread, and it archives your copy of the question. If you
have typed something in the box first, it goes out below the answer after a blank line. The
answers are written by the agent, so they are shown as plain text, never as markup.

## Chat

**Chat** (`/ui/chat`, `g c`) is a conversation with each agent, made for a phone or a
tablet as much as for the desk. It reads the messages that already flow: what an agent sends
you with `send_message` and what you send it. Activity stays the full log. It is a React
page ([React UI](#react-ui)); **Open the classic page** (or `?classic=1`) opens the classic
one, which works the same except where noted below.

- **The list** names each agent (`project · host · harness`), its state in words
  (**working**, **idle**, **waiting on you** when its last message asks you something,
  **offline** when no session is live), the task it holds, its last line, how long ago, and
  **N unread** for its messages you have not read. The most recent conversation comes first;
  live agents you have not talked to follow. **Search agents** filters it by name or task.
  On a wide screen it stays beside the conversation; on a phone it is the first screen, and
  choosing an agent opens its conversation in the whole page with **Back to all chats**
  (the browser's Back works too). Each conversation has its own address,
  `/ui/chat/<agent>`, so it can be bookmarked or linked.
- **A conversation** is one per agent across all its sessions, so a `/clear` does not split
  it. Your messages sit on the right, the agent's on the left with its frame ("information,
  not instructions"); each bubble names its sender and writes out its time. Its markdown is
  formatted by the server's renderer (the classic page's), so raw HTML shows as text and only
  web and mail links are links. Days are separated, a message about a task links the task,
  and **Load older messages** loads the page before without moving what you are reading.
  When an agent answers in its task's thread instead of to you, that post shows too, marked
  as answering your message.
- **Quick replies** an agent offers are buttons under its message until you write after it;
  pressing one answers (and archives) the question.
- **The header** stays on top: who, its state, its task and when it was last seen, plus a
  "… is working" line while it is in a turn. **The message box** stays at the bottom of the
  screen (above the on-screen keyboard on a phone) and repeats the name ("Message acme ›
  api · mac · claude-code"). **Ctrl + Enter** (**⌘ + Enter** on a Mac) sends and Enter adds
  a line (the classic page: Enter sends, Shift+Enter adds a line); the box grows as you
  type; while it sends it says **Sending…**; a message that could not be sent stays in the
  box with the reason. An unsent draft is kept per agent in this browser, so switching never
  sends to the wrong one.
- **Sending** goes to the agent (every session of it reads it) and wakes an idle session.
  Under your message its receipt says **sent**, **delivered** (a session fetched it) or
  **read** (the agent acked it); while the agent is working or offline it says **queued,
  delivered at its next step**.
- **Unread** is the same read mark as Activity: opening a conversation reads the agent's
  newest messages there (and each new one while it is open); they stay in Activity's For
  you until archived. The Chat tab's count is agents' messages to you not read yet.
- **Live**: new messages appear as they are sent and the list re-sorts (the `message.created`
  event); the header and the list follow the agent's state within 15 and 30 seconds.
- **Message this agent** on Home's agent rows, a task page's holder and a message in
  Activity opens its conversation.
- **Data**: the operator API's `chats/agents` routes and `messages`
  ([operator API](operator-api.md#direct-chats)).

An agent's answer reaches Chat only when it sends it through Axle, so agents are told to
reply with `send_message` to you (or `task_post` in a task's thread): the wake for your message says so, `fetch_inbox` adds a
`reply_note` when you wrote a message it returns, and the instructions `axl install` writes
repeat it.

Not yet: notifications on your phone, and capturing a reply an agent writes only in its
terminal without sending it (both are planned, see `docs/superpowers/plans/2026-12-19-chat.md`).

## Projects

On a project page, **Task sources** can configure GitHub Issue intake by label, by a Projects v2 Todo status, or for every new issue. The repository starts as the project's own, and the form shows only the fields the chosen intake mode uses. Enabling a source checks Issues read access, then Issues write access through Axle's one GitHub capability check ([what each credential can prove](delivery.md#what-each-credential-can-prove)): an App by its installation's grant, a stored token by its check, and a token Axle has not checked by its user's role. A missing permission refuses the save; the reason on the field names the cause and where to fix it. When GitHub does not confirm the permission (a token whose role is enough: the role is its user's, not the token's own), the source saves and the form shows a note saying so until the next save. A refused save stays on the project page with the entered values and the reason on the field. Imported tasks show a GitHub issue link and use the normal plan gate. See [GitHub Issue task sources](task-sources.md) for configuration and lifecycle details.

<img src="images/projects.webp" width="1440" alt="The Projects page: a search field, then one row per project with its key, tasks by state, delivery stages, autonomy and delivery health, and an Open link to the project's page.">

Projects appear here on first contact. **Projects** lists every project, whatever the
[project scope](#the-top-bar), one row each: the display name (it opens the project's page),
"local to mac" for a [local project](concepts.md#local-projects), a source chip ("GitHub
App · acme" for a repository an App installation listed, "agent checkout" for one an
agent's checkout named first), the key (a plain `host/path` key links to its repository)
and when it first appeared. A second line gives its
state in words: tasks by state (**open**, **claimed**, **blocked**, **review**,
**shipping**, each a link to that column on the Board), its delivery stages ("Stages: In PR
· Merged · Released", or "Stages: off"), its autonomy ("Autonomy: pick up", or the amber
"Autonomy held · …"), its delivery source ("Delivery: ok", a failure, or "no GitHub
source"), and whether peers' requests auto-start. **Open <name> →** ends the row.

Above the list, four filters sort every project into exactly one of them, each a word with
its count: **Active** (the default), **Hidden** (you hid it from its page), **No longer
visible** (every App installation that listed its repository has stopped listing it) and
**Archived on GitHub** (its repository is archived). A hidden project counts as Hidden even
when its repository is also gone or archived, and a gone one as No longer visible. Each
filter is a plain link (`?show=hidden`, `?show=gone`, `?show=archived`) that keeps the
search; rows outside Active carry their state as a chip in words ("hidden", "no longer
visible to the GitHub App", "archived on GitHub"), and an empty filter says what it would
hold. When projects are imported from an App listing, hidden or shown, or drop out of (or
come back into) an installation's view, the rows and the counts refresh in place; the
search box keeps what you typed.

**Search projects** narrows the current filter by name, key or machine as you type (without
JavaScript, press **Search**; `?q=` is the same search as a link). With nothing left it says
so. An old link to a row (`/ui/projects#project-<id>`) opens that project's page.

When the server has a GitHub credential (or has received a webhook), a **GitHub webhooks**
block sits above the list. It says in words whether [webhooks](delivery.md#webhooks) are
healthy ("Webhooks healthy." or the warn chip "Webhooks not healthy" with the reason, such
as a bad signature after the last good delivery), how often the engine reconciles because of
it ("Reconcile every 10 min", or "every 90 s while webhooks are not healthy"), and one line
per source (an App installation by its id and account, such as "Installation 77 · acme", a
repository webhook by project, the App without an installation, unverified requests): the last delivery and its event, and the last day's
counts by outcome. With no delivery yet it says where to point the webhook.

### Moving a local project to its git remote

A folder without a git remote has a [local project](concepts.md#local-projects), shown as
"axl-saas · local to mac", with no repository link. Once that folder has a remote and an
agent has started there, the project's row on the list, and the top of its page, carry an
amber **Git remote found** box: "axl-saas now has a git remote: github.com/acme/axle-saas"
and a **Move tasks and history to it** button. It appears only on the project of that exact
folder. Pressing it renames the project to the git key, or, when a project with that key
already exists (the box says so), merges this one into it, and opens the page of the project
it became. The board then shows the tasks under the git project. Nothing changes until you
press it. A clone or worktree whose `origin` is a local checkout counts as having that
checkout's remote, so a `local/` project an older bridge made for one gets the box too.

When there is no box (the folder has had no session since it got its remote, or the bridge
never saw one), move it by hand: a local project's row and page carry **Move into another
project…**. Its dialog has a searchable **Move into** picker of this scope's git projects
(never local ones, nor projects of other scopes) and says what happens: the local project's
tasks, messages, history, agents and their sessions, settings and delivery move into the
project you choose, which keeps its own name and key, and the local project is removed. Its
key and folder keep leading to that project, so running sessions and old links land there.
**Move project** merges it exactly as the box does when the git project already exists, and
opens the target's page. The button shows only when the scope has a git project to move
into; a git project has none.

### A project's page

`/ui/projects/<id>` has the project's name, key and machine, then **Rename…** (and, for a
local project, **Move into another project…**), **Hide** (or **Unhide**), **Open board**, **Standing jobs** (the project's [standing jobs](#standing-jobs)) and **Settings for <name>** (its overrides on the [Settings page](#settings)).
**Hide** takes the project out of the list's Active filter and the project pickers; its
tasks, board and history stay as they are, and **Unhide** brings it back. Open Projects
lists and pickers in other tabs follow at once. An
**On this page** index (a row of links on a phone) jumps to its sections; each section has
an address of its own (`#delivery`, `#webhook`, `#autonomy`, `#wake-ups`, `#overrides`, `#knowledge`,
`#findings`, `#docs`), so
the board's autonomy chip, Home's "Autonomy held" row and the Settings page link straight
to the part they are about.

Short acts open a dialog that says what happens before you confirm: **Rename…** (a field
for the new display name; the key stays the same), **Rotate secret…**, **Delete webhook…**
and **Turn autonomy off…**. Without JavaScript each is a disclosure with the same sentence
and button, so every act still takes a second, deliberate click.

- **Summary**: for a hidden project, "Hidden 2d ago" and what that means; for a repository
  the GitHub App no longer lists or that is archived, a chip saying so; one line per App
  installation that listed the repository: "Last seen via the GitHub App installation acme
  1h ago as acme/web" (the account links to the installation's settings on GitHub), or "No
  longer listed; last seen … gone since …". Then the GitHub source's health ("GitHub: ok, checked 40s ago" or the failure in
  words, and the token's expiry when GitHub reports one), or that the project has no GitHub
  source. Without `AXL_GITHUB_MERGE_TOKEN`, a project using the GitHub source shows "Review
  rounds not requested": Axle cannot post `@codex review`, so each PR's agent is asked
  instead (see [review rounds](delivery.md#review-rounds-and-findings)).
  **Reprioritize backlog** files one plan-first, high-priority task, "Reprioritize the
  backlog", created by you and routed like any other (autonomy, the fleet, Run on fleet).
  Its body is the brief: the [Queue](#queue) in pick order and the [Backlog](#backlog) in
  rank order (at most 200 each, `id · priority · unblocks N · title`) and the rules. The
  agent that plans it proposes a new order with [`task_propose_plan`](mcp-tools.md#task_propose_plan)'s
  `order`, a reason for each task. Pressing the button again while that task is live opens
  it instead of filing another. With fewer than 2 open or backlog tasks the Summary says
  so instead of showing the button.
- **Knowledge** (`#knowledge`): the project's [knowledge](concepts.md#knowledge), in two
  subsections.
- **Findings** (`#findings`): the short notes agents post with
  [`knowledge_post`](mcp-tools.md#knowledge_post), pinned first, then newest (at most 50). Each row shows its kind in words
  (**fact**, **failed approach**, **patch summary**, **suggestion**), its status (**open**,
  **superseded**, **resolved**, **archived**) and **pinned** when pinned, the title, its
  paths and symbol, the evidence (a commit sha or `#n` links to the repository, a URL links
  as it is), the author ("you" for a note you posted) and its age, and a link to its task.
  **Body and history** expands to the body and every history entry (posted, folded with the
  title it replaced, superseded, resolved, pinned, unpinned, archived, forgotten with its
  reason), with who and when.
  Filter by **Kind** (docs are not listed here) and **Status**; without **Show closed** only open notes are listed
  unless a status is picked. **Pin**/**Unpin**, **Resolve** (an open note), **Archive** and
  **Forget** (with an optional reason in the box before it) act at once and keep the
  filters. Forget archives the note and keeps agents from posting it again for 14 days;
  you can still re-add it yourself. Titles, bodies, paths and evidence are agent-written and
  shown as text. The section does not refresh live; reload to see new notes.
- **Docs** (`#docs`): one row per open doc, pinned first, then by name. Each row shows the
  name, which links to the doc page, the title, the version ("v4"), the size, the author
  ("you" for a doc you posted) and its age, and **Archive** and **Forget**.

**A doc's page**, `/ui/projects/<id>/docs/<doc>`, shows the name, the title and "Written by
<agent> · v4 · 3 d ago", then the body rendered as Markdown in the peer-text box: the
rendering is sanitised and raw HTML shows as text. **Versions** lists every version
(number, who, when, size), each linking to `?version=n`, which shows that version under a
banner "Version 2 of 4 · not the current text" with a link back to the current one. The page
is read-only; there is no editor.
- **Delivery**: four checkboxes (**In PR**, **Merged**, **Released**, **Deployed**) and
  **Save delivery**. Tasks with a PR move through the ticked stages after the agent
  completes them; done means the last one ticked. Unticking all turns stages off and
  finishes any task still delivering. See [Delivery stages](delivery.md). The same form sets
  the **Release source** (**GitHub releases**, **GitHub tags**, **Generic only** or
  **None**), the **Tag prefix** (such as `v*` or `web-v*`: at most 64 characters of
  letters, digits and `. _ / -`, with an optional `*` at the end; blank for every tag), the
  **Deploy source** (**GitHub deployments**, **Generic only** or **None**) and the
  **Required environment** (default `production`; letters, digits and `. _ -`, at most 64).
  The GitHub options and the tag prefix appear only for `github.com` projects; see
  [Released and Deployed from GitHub](delivery.md#released-and-deployed-from-github).
- **Webhook** (only when the server has `AXL_SECRET_KEY`; otherwise it reads "Webhooks need
  AXL_SECRET_KEY on the server."): **Create signing secret** shows the webhook URL and its
  secret once, with "Copy it now; it is not shown again."; afterwards only the URL, the
  secret's fingerprint, **Rotate secret…** (a new secret, same URL, shown once; reports
  signed with the old one are refused until it is updated) and **Delete webhook…** (its URL
  stops answering). Under the URL, **Task hook URL** is the same hook under `/hooks/task/`,
  for events [`work.triggers`](configuration.md#event-triggers) turns into tasks (same
  secret; see [task hook](delivery.md#task-hook)). **Recent signals** lists the last 10 released and deployed signals with
  their version, environment, source, outcome (`applied`, `unmatched`, `duplicate`,
  `refused`), how many tasks moved and when, so a mistyped environment is visible. See
  [generic signals](delivery.md#released-and-deployed-generic-signals).
- **Autonomy** reads **Autonomy · off**, **Autonomy · pick up · running**, or, when held,
  **Autonomy · held: Claude week 81%** (an amber chip with the word "held" and what holds
  it), then:
  - the mode, with **Change it in Settings** (the project's `work.autonomy` row);
  - **Limits**: one line per harness account the project's live sessions use, such as
    "Claude (mbp) 5h: 62% · week: 81% (resets Tue 09:00) — holding" (a window at the limit
    names its reset; holding lines are amber). A named [account](cli.md#axl-account) is
    named too: "Claude (mbp, work) …" in lines and holds, "Claude (work) 5h 62%" in chips;
  - a hint to run `axl install --statusline` when a subscription session has no limit
    reading (autonomy holds it until one arrives);
  - "API budget: $4.10 of $20.00 used today, $15.90 left", only while an API-key session is
    live;
  - **Holding**: every hold in words; **Nudging**: the tasks autonomy is resuming, "nudge 2
    of 3" and when the next step is due; **Waiting for an agent**: open tasks pick up
    offered that nobody claimed, with when they are offered again, and queued tasks that
    were not routed, with the `not_routed` note saying why;
  - **Recent autonomous wakes**: the last five, with what started each one (resume, pick up,
    chain) and why;
  - **Turn autonomy off…**: the kill switch. It sets the project's `work.autonomy` to `off`
    at once and clears the wake reservations autonomous wakes left (logged `expired`). A turn
    already running is not interrupted; no new one starts. It leaves other projects alone;
    Settings turns it back on.

  The section, like the board bar's autonomy chip, refreshes in place on live updates and
  every 30 seconds; while its dialog is open it waits until you close it.
- **Wake-ups**: whether **Auto-start work requests from other agents** is on for the project
  (off by default: when on, peers can start work there without asking you; "Changes still
  land on branches and PRs you merge.") with **Change it in Settings**, where it, quiet hours
  and the other wake-up settings are changed.
- **Overrides**: each setting this project sets for itself, with its value here and a link
  to change or reset it in Settings; "No overrides" when it inherits everything.

When the GitHub source is unhealthy for a project with stages, a warn banner under the top
bar says so ("GitHub token rejected since 10:02 — delivery stages are paused.") until the
next good poll.

### Standing jobs

A standing job is a named, long-lived duty in a project, such as "Issue intake" or "Release
captain": it routes a kind of task to one agent with standing instructions. It grants no
permissions; it only says who handles that kind of task and what they are told. (It is not
a user role.) `/ui/projects/<id>/jobs`, linked as **Standing jobs** from the project's
page, lists the project's jobs by name, one row each: the
name, **Enabled** or **Disabled** in words, "Agent: claude-code@mac" (or "No agent
pinned"), the attached task sources ("Sources: GitHub issues (github.com)", or "none"),
the standing instructions, and under **Schedules:** the recurring schedules
(`work.schedules`) that name the job, by name: each line gives the cadence ("Repeats daily
09:00" for a preset, "Cron 0 6 * * mon" for a cron expression), the **Next run** in the
server's time zone, as the schedule editor computes it, and an **Edit in settings** link to
the project's schedules on the [Settings page](#settings). A job no schedule names shows "No
schedules". The list is read-only; schedules are edited in settings.

- **Edit** opens the job's form in place; **New standing job** under the list is the same
  form, empty. **Name** (unique in the project, at most 80 characters), **Standing
  instructions** (at most 8,000), **Pinned agent** (the searchable agent picker over the
  project's agents; **No agent pinned** leaves the job's tasks to any eligible agent) and
  **Task sources** (a checkbox per source set up under the project's **Task sources**; a
  source routes to one job, so ticking one another job has, as its hint says, moves it
  here). **Close the GitHub issue when this job's task is cancelled** adds the cancellation
  reason and closes the linked issue; it requires Issues write access. **Create standing job**
  or **Save standing job** saves it. A name the project
  already uses, a blank name or an agent of another project is refused on the page with
  the reason, keeping what you typed.
- **Disable** stops a job routing anything until **Enable** turns it back on; it keeps its
  settings and sources.

A task that came through a job carries a quiet **Standing job: Issue intake** chip on its
board card (both densities) and on its task page, where it links to the job's row. On
[Home](#home), an agent row adds "handles: Issue intake, Release captain" for the enabled
jobs that pin it.

## Fleet

**Fleet** (in More › Admin, `/ui/fleet`) lists the machines that run tasks for you without a
terminal, the runs queued and running on them, and the last 50 runs that ended. See
[Fleets](fleets.md) for what a node is and how it runs a task.

- **Nodes**: each node's name and state in words ("Online", "Offline since 2026-12-21
  14:02 UTC", "Draining", "Not connected yet"), how busy it is ("1 of 2 busy"), each harness
  it offers with its version and "Signed in", "API key" (signed out, but a vault API key
  bound to it lets it take runs; it needs `AXL_SECRET_KEY`) or "Needs sign-in" (with "API key
  bound to another node" when the only key for it is bound elsewhere; on a Kubernetes node,
  `executor:k8s`, which cannot sign in, it reads "Bind an API key" and links to Provider API
  credentials), its permission profile in
  words ("Sandboxed: edits and listed commands only" or "Full: no prompts, no sandbox"), its
  last heartbeat, its axl version and platform, its executor ("Executor local", from a
  label `executor:<name>`) and each label as a chip. A node whose executor is not `local`
  adds "Its scripts run with the rights of the user who runs `axl node`". **Drain** stops it taking new runs (the runs
  it holds finish); **Undrain** lets it take them again; **Remove…** revokes its token after
  a confirm, and a run it holds is lost.
- **Queued and running** and **Recent runs**: each run's short id (`run-1a2b3c4d`, a link to
  its page), task, status and outcome in words, node, harness, and when it was queued and
  ended. A run with a selector says what it needs ("Needs labels arm64"), and a queued run
  says why it waits ("Waiting because: No node is online"). The page refreshes itself every 10 seconds.
- **Connect a node**: name the node (letters, digits, dots, dashes or underscores) and
  **Create node code**. The code is shown once, works once and expires in 15 minutes, with
  the two commands to run on the node: `axl node enroll --code … --name … --server …`, then
  `axl service install --node` (see [Fleets](fleets.md)).

Without `AXL_SECRET_KEY` a banner says "Runs use each machine's own GitHub credentials: set
AXL_SECRET_KEY to give runs short-lived App tokens" (see [configuration](configuration.md)).

### A run's page

`/ui/runs/<id>` shows one run: its status and outcome in words ("Failed", "Lost: its node
went quiet"; "Completed the task", "Submitted a plan", "Blocked the task", "Released the
task", "No progress"), the node and slot, harness, attempt (and the run it retries), who
asked for it and when, when it started and ended with its exit code (or its time limit while
live), the branch and head it pushed, and the task's pull request. Under it: the summary and
error the node reported, the run's events, and its log: the node's own lines and the
harness's error output, with the harness's raw JSON output folded behind **Show raw
output**, and the last output the node kept behind **Last output the node kept**. While the
run is live the page refreshes every 5 seconds and offers **Cancel run…** (a confirm); it
keeps refreshing after the run ended until its outcome is recorded (for up to 10 minutes).
Once it ended, **Retry** queues the task again on the same harness.

## Tokens

<img src="images/tokens.webp" width="1440" alt="The Tokens page: Connect a machine with a one-time code form, then the active tokens, each with its state in words, last use, host, a Rename host field and a Revoke button that opens a confirm.">

`/ui/tokens` holds every credential Axle works with, in labelled sections, each with a line
saying what its tokens are for:

- **Machine tokens** (`#machine-tokens`): the bearer tokens your agents' machines sign in
  to Axle with. **Connect a machine**, **Waiting to connect** and **Active tokens**.
- **Devices** (`#devices`): phones and other clients that act as you through the
  [operator API](http-api.md#operator-api-v1operator). **Pair a phone** and **Paired devices**.
- **GitHub tokens** (`#github-credentials`): the credentials Axle reads and merges with on
  GitHub, see [GitHub tokens](#github-tokens).

Fleet tokens are not shown yet: no fleet credential exists.

### Machine tokens

One row per agent token: label, state, last use and creation time. The last use is
recorded at most every 5 minutes per token, so it can lag a busy token by that much.
**Revoke** cuts a token off at once, after a confirmation: every request checks the token
again, so its very next request is refused (a revocation from `axl token revoke` too). The
UI never shows an existing token's value.

A token is a machine: every `axl login` or `axl install` mints one for the machine that
ran it. Each row also lists the **host** names that token's sessions reported in the last
14 days. When two tokens report the same host, both rows show **Same host name:** with the
other token's label: those two machines are one agent under that name, sharing its inbox,
claims and leases, so rename one of them.

**Rename host** renames that machine: its agents move to the new name with their history (its
local projects stay "local to" the name they were first seen under),
and the old labels keep resolving to them. A name another machine uses is refused. The
machine's own `~/.axl/config.toml` still says the old name until you run
`axl host rename <name>` there (which then has nothing left to move, and saves the name);
meanwhile its sessions land on the renamed agents anyway.

Active tokens with more than one scope grant list their scopes in the row. To add a grant,
enter a scope ID and select **Grant scope**. Run `axl scope list` with a token that has the
scope to find its ID; a hint beside the **Scope ID** field says so too. Select **Revoke scope** beside a scope to remove that grant. If you
remove the scope for this Tokens page, the token leaves the list. To remove all access,
use **Revoke** on the token itself.

### Connect a machine

Give the machine a label and press the button: the page shows, once, a one-time code with
two ready-to-copy commands, the one-line installer
(`curl -fsSL https://axle.example.com/install.sh | sh -s -- <code>`) and
`axl install --server <url> --code <code>` for machines that already have `axl` (it also
configures the harnesses). The code works once and expires after 15 minutes; only its label and expiry
are listed afterwards, under pending connections, where **Revoke** cancels it. If the server
has no `AXL_PUBLIC_URL` the form is replaced by a hint to set it.

### Approving a login

When someone runs `axl login` without a code, it prints a short code and opens `/ui/connect`.
Sign in, enter or confirm the code, check the machine name, and **Approve** or **Deny**. The
CLI then collects its token. Requests expire after 10 minutes.

An operator client's login (`"purpose": "operator"`) asks **Let this device act as you?**
instead, with a warning that approving grants access to act as you, and a **Role** choice:
**Device** (the default: everything but managing devices), **Owner** (also manages devices)
or **Teammate** (tasks only).

### Devices

**Pair a phone**: name the device and press **Create pairing code**. The page shows, once, a
QR code, the pairing code and the pairing link the QR holds
(`axle://pair?url=<server>&code=<code>`; never a token). Scan it with the Axle app, or type
the code there. The code works once and expires after 5 minutes; until then it is listed under
**Waiting to connect** as a phone pairing, where **Revoke** cancels it. The phone gets an
operator token with the role `device`. Without `AXL_PUBLIC_URL` the form is replaced by a
hint to set it.

**Paired devices** lists every live operator token: its label (the name you gave, then the
device's own name), role, last use and creation time. **Revoke** cuts a device off after a
confirmation; its next request is refused. What a device can do is in
[the operator API threat model](operator-api-threat-model.md).

### GitHub tokens

The **GitHub tokens** section (`/ui/tokens#github-credentials`; it was under Settings before)
holds the credentials Axle reads pull requests, checks and deployments with, and merges
with. It lists every credential the server uses for [GitHub](delivery.md#github-credentials),
server-wide, in the order Axle tries them: the GitHub App (env or stored),
the stored **Read token** and **Write (merge) token**, then the environment tokens
`AXL_GITHUB_TOKEN` and `AXL_GITHUB_MERGE_TOKEN`, which read "Set by the server's
environment; change it there". Each row shows the login (the App's `<slug>[bot]`; an
environment token's login is not read), the token's **last 4 characters only**, its expiry
if GitHub gave one, when a stored token was last checked with the result per project
repository ("Has every permission Axle needs", "Missing Deployments: read", "Cannot reach it"),
and what it is used for: reading, writing and merging, and posting review requests when
`review.request_as = pat`. In Axle itself there is one owner per workspace, so tokens are
per workspace; an embedder can attach tokens per user through `GithubCredentials`
(`ReviewContext`). An environment token that a stored token of the same role
replaces says "Not used while a stored … token is set".

**Create a token on GitHub.** Above the add form, **Create a read token on GitHub** and
**Create a write token on GitHub** open GitHub's new fine-grained token form in a new tab,
on the GitHub that `AXL_GITHUB_API_URL` names (`https://api.github.com` opens github.com; a
GitHub Enterprise Server `https://ghe.example/api/v3` opens `https://ghe.example`). The form
comes pre-filled with a name (**Axle read**, **Axle write**), a description, a 90-day expiry
and the permissions: read asks for Pull requests, Contents, Commit statuses and Deployments
(read); write asks for Contents and Pull requests (write), which merging, retargeting and
review requests with `review.request_as = pat` need. Choose the resource owner and the
repositories there. GitHub's form has no Checks permission for fine-grained tokens, so
none is asked for; `axl github token` fills in the same permissions. Beside each, **or a
classic token (repo scope)** opens the classic token form with the `repo` scope, for an
organization that does not allow fine-grained tokens.

**Add or replace a token.** Choose the role (**Read** or **Write**), paste the token into the
password field and press **Check and store**. Axle checks it against every project
repository first, exactly as `axl github token` does, and stores it only when GitHub accepts
it; it replaces the stored token of that role. The section then shows the login, the
permissions per repository and any repository the token cannot reach; a failed check says
why ("GitHub rejected the token: it is mistyped, expired or revoked.") and stores nothing.
The token is never shown again, written to a log or an event, or kept in the field. Storing
needs `AXL_SECRET_KEY` on the server; without it the section says plainly that GitHub
tokens can't be stored here, in place of the form and the create links.
A token stored while the server runs without that kind of credential is used from its next
restart, and the result says so.

**Remove** a stored token with **Remove…** and its confirm dialog: Axle stops using it at
once (its sealed value is wiped) and falls back to the environment token, else the App. When
`review.request_as` is `pat` somewhere and no other write token is set, the dialog says
review requests will then be posted with the GitHub App, and the section keeps a warning
until a write token is added. Environment tokens cannot be removed here. With JavaScript the
add answers in place; without it the Tokens page reloads with the result. The forms post
to the same addresses as before (`/ui/settings/github/tokens`,
`/ui/settings/github/credentials/<id>/remove`).

## Settings

The **Agent profiles** link opens `/ui/capabilities`, the agents to choose from. An agent's
**Declared capabilities** page edits its profile, one `capability=capable`,
`capability=incapable` or `capability=unknown` per line; an unlisted capability is unknown.
Profiles are declared by you or the agent itself (with `capability_profile`): Axle never
detects hardware, models or skills. Notes an agent wrote are kept when you save but not
shown. **View claimable tasks and fit** opens `/ui/offers?agent=…`, what that agent could
claim now in [fit order](mcp-tools.md#task-sizing-and-fit), each with its size and fit. Tasks
whose requirements the profile does not declare are left out for their first four days;
the page says how many and **Show all N lower-fit tasks** lists them. Fit is advisory: the
claim still checks every rule.

The **Config repo** link opens `/ui/settings/config-repo`: the bound workspace config repo,
its branch and trust setting, the `axle.toml` commit in force, the last synced commit, a push
waiting to be read, the last sync's result (with its error) and how many changes wait for
approval. It also lets you enter a config-file setting value, review the repository, path,
base branch and diff, then explicitly confirm opening a PR as the Axle App. This creates a PR
without changing the local settings value; bind with `axl config bind`.

The **Agent context** link opens `/ui/settings/context`. It shows the workspace instruction
layer, the selected project's layer, and the exact composed bundle produced by the same
`service::context::compose` function used by `GET /v1/context` and `whoami`. The selected
project follows the top-bar scope unless the page URL explicitly names a scope. Edit either
layer from the linked Agent context setting in Settings. The SessionStart previews use the
same composition path and serialized output budget as the hook, including compiled rules,
the configured opening prompt and the Codex `systemMessage`. They assume no
session-specific handoff, held tasks, notices, or mail; these may use more of the runtime
budget. Runtime caps serialized hook output at 8,000 bytes; the page also shows the task's
10,000-character display reference.
OpenCode does not use the SessionStart hook; it receives the fixed MCP server instruction
string, as do Claude Code and Codex at MCP initialization. The page shows that string and
its 4,096-character display budget separately. It is independent of workspace and project
instructions. The display budgets do not change runtime limits.

Four sections manage skills, sources and plugins. Every action is a form with the session's CSRF
token and calls the same service as [`axl sources`](cli.md#axl-sources).

- **Needs you** shows each open source update (a review, an automatic update, or a repository
  that moved) with its reasons and every changed file's diff. **Approve** and **Reject** make
  the same decision as the card on the home page's Needs you, and return here. Approving an
  update to the official marketplace before its install card says to approve the install
  first; removing a source closes its open cards as superseded.
- **Sources** lists every source, labelled **official** (the official marketplace,
  `registry.official_repo`) or **untrusted**: where it applies, its mode and why it is or is not served,
  the live commit, its policy and how many commits its ref is ahead of the live one, the
  licence GitHub reports, the parts its read dropped, and its state for the page's project.
  The licence and the count are read when the source is added or refreshed; between those,
  a newer commit the hourly poll saw is named instead. The form adds a repository
  (`owner/repo[@ref][:path]`) with a mode: **Add for this project** on a project's page, and
  **Add for all projects** (the server has one owner, so all of your projects are the whole
  workspace). **Refresh** reads the source again, **Pin** stops polling it at the live commit
  (**Unpin** follows its ref again, with review), and **Remove** unsubscribes it. A source
  from a config file is listed too, read-only, with the file it comes from (**From this
  project's .axle/config.toml** or **From the workspace repo's axle.toml**) and **Change it
  in its file** in place of the actions; its state reads **Not served: the source added here
  takes its place** when a source added here for the same repo applies to the project and is
  not personal.
  On a source for all projects that is not `serve`, **Install on fleet runs** turns on
  `auto_install`: [fleet runs](fleets.md#skills-and-plugins-on-a-run) install its approved
  plugins themselves (**Stop installing on fleet runs** turns it off). This page is the only
  place it is set: no MCP tool or CLI command changes it, and neither a source for a project
  list nor a config-file source takes it.
- **Skills** lists the skills a session here is served: the source, the commit, a digest (the
  first 12 hex digits of the SHA-256 of the skill's text) and its state, with each description
  as its source wrote it.
- **Plugin installs** is a table of each machine (host and harness) and plugin from an expected
  source, as its SessionStart hook last reported: the project (or all projects for a
  machine-wide install), the installed version and commit, the install scope (and whether the
  marketplace auto-updates), and the answer the machine gave to Axle's install or update
  question. On the workspace defaults it shows every project; on a project's page that project
  and the machine-wide rows, with **Show all projects**. **Ask again** forgets the answer, so
  the question comes back at that machine's next session start (see
  [Updating installed plugins](sources.md#updating-installed-plugins)).

On a project's page, **Turn off here** stops serving a source or a single skill to that
project's sessions at once (the next `whoami` or SessionStart sees it); **Turn on here** undoes
it. A source the workspace repo's `axle.toml` locks (`lock = ["source:<owner>/<repo>"]`)
cannot be turned off: its button is disabled, and a disable stored before the lock shows as an
error and is ignored. A source the project's `.axle/config.toml` turns off (`[context] disable`)
reads **Off for this project (by .axle/config.toml)** and has no switch: change it in the file.
**Not served** lists skills dropped by a disable, a name clash, the
50-skill cap, a first read still running in the background, or an unpinned marketplace entry
in a `pin` or `review` source. On the workspace defaults the lists show what applies to every
project, without the switches.

Agent context repositories are pinned to a resolved commit and bounded before Axle reads their
files. Standalone skills are read as text; executable plugin parts are listed as dropped and
put in **Needs you** for a first owner decision. See [Agent context sources](sources.md) for
the source fields, supported layouts and fetch limits.

The install card on the Needs you page lists what the plugin runs: a table of each hook, MCP
or LSP server, binary, monitor, mod, agent, dependency plugin and npm package, with what it
runs and a link to its file at that commit. A plugin that runs nothing says so. For an update,
**Changes since** the live commit comes first, with the entries **Added** and **Removed**.
Everything in the table is text from the plugin's repository, framed as information.
The official marketplace's card names it and its pinned commit; **Approve install** there
makes that commit live, which is what starts serving it (nothing from it is enabled before).
Only one such card is open at a time: when it is asked again at a new commit, the older card
closes as superseded and leaves **Needs you**.
Other repositories' cards say **Untrusted · from owner/repo**.

**Installed commit not approved** appears when a machine reports an expected plugin installed
at a commit other than the one you approved ([Installing expected plugins](sources.md#installing-expected-plugins)):
it names the plugin, the machine and both commits. **Mark resolved** closes it; the same
commit on the same machine does not raise it again.

`/ui/settings` holds your preferences. **Your defaults** apply everywhere; each
project can override them for that project. Settings follows the bar's [project scope](#the-top-bar):
in **All** scope it edits **Your defaults**, and in a project scope it edits that project's
overrides. The **Editing** line names the target; use the top bar to change it. Deep links
with `?scope=user` show your defaults and `?scope=<project id>` show that project's settings.
A sentence under it says
what you are editing: "Your defaults: projects inherit these unless they override them",
with how many are overridden somewhere, or "Overrides for axle: 4 set here, the rest
inherited from your defaults".

For the instance admin, a line under it links [Server health](#server-health).

Anything a project does not set is inherited: from your defaults, else from the built-in
default. Every row says where its value comes from ("Built-in default", "Your default",
"Inherited from your defaults", "Overridden for this project", the last with an amber
**Overridden** label) and a value set in that scope has a **Reset to inherit** (on your
defaults, **Reset to built-in default**). On your defaults, a row that a project overrides
names it: "Overridden in: axle, web-app", each a link to that project's row. Keys that only
make sense as defaults (where `/ui` lands, the theme, the all-projects budget) read "Set in
your defaults only" on a project, with **Change in your defaults**.

Values can also come from [config files](configuration.md#settings-from-config-files) in
git. Such a row says which file and commit: "Set by the workspace repo's axle.toml @
abc1234" or "Set by this project's .axle/config.toml @ abc1234". A value set on the page
over a file's adds "; overrides axle.toml" (or ".axle/config.toml"), and its Reset brings
the file's value back. A key the workspace repo's `axle.toml` locks reads "Locked: …",
says "Locked by the workspace repo's axle.toml @ abc1234: change it there, not here", and
its controls are disabled.

When a file changes a gated key, the key's row shows the change in an amber box: "Waiting
for you: the workspace repo's axle.toml @ abc1234 changes this from 2 to 3. Until you
approve, the current value stays in force", with **Approve change** and **Reject change**. A line at the
top of the page confirms the decision, or says the change was no longer waiting (decided
already, or replaced by a newer file). A **Config files** block at the top of the page
lists a file whose newest version was refused, with every reason and its commit, and says
which version is still in use; a change to `axle.toml`'s lock list, with the same two
buttons; and a registry subscription or extension change, with the live repo-local rules it
moves and a link to review it on the Registry tab. On your defaults it shows the workspace repo's file; on a project, that
project's `.axle/config.toml` too.

The keys are grouped in sections: **Interface** (`ui.*`), **Work and wake-ups** (with `harness.*`), **Autonomy**
(the `work.autonomy*` keys), **Review**, **Delivery**, **Needs you**, **Handoff**,
**Knowledge** and **Done**. The **Sections** index beside them (a row of links on a phone) jumps to each and
counts its rows. **Search settings** narrows the rows by label, key or help as you type,
hides sections with nothing left, and says "No setting matches …" when none does; without
JavaScript press **Search** (`?q=` is the same search as a link). Each row shows the first
sentence of its help; **More…** opens the rest.

See [knowledge embeddings](configuration.md#knowledge-embeddings) for the available
settings and their built-in defaults.

**Saving.** A change saves as soon as you make it: choosing an option, ticking a box, or
leaving (or pressing Enter in) a field you edited. The row updates in place, and a note in
the corner says what was saved ("Saved Board column cap: 20 cards.") with **Undo**, which
writes the previous value back (for 10 seconds; it is a new change in the log, so Undo can
itself be undone). A value the setting does not accept is not saved, and the note says why.
Changing the theme reloads the page. Without JavaScript each section has one **Save**
button (such as **Save review**) that saves the section's changed rows together; rows you
did not change are left alone, so a project never takes on your defaults as its own. Every
change takes effect at once and is kept in an append-only log. Agents can read the settings
([`settings_get`](mcp-tools.md#settings_get), `whoami`,
[`GET /v1/settings`](http-api.md#get-v1settings)) but never change them.

**Lists of globs.** <a id="lists-of-globs"></a> Auto-merge risk tiers (`delivery.auto_merge_tiers`) is not typed as
JSON. Its row takes the full width: **Default for unmatched paths** (Low risk or High risk),
**Presets** (a searchable multi-select: type to filter, choose with Enter or a click, and
each chosen preset shows as a chip you can remove; the built-in presets, `rust` to `docs`,
are one group and your own, `custom:<name>`, another, each with its description; a saved
name that no longer names a preset stays selected, labelled "(unknown)", until you remove
it; see [Configuration](configuration.md#settings-in-the-database)), then **High-risk paths** and **Low-risk paths**, each one glob per line (`src/store/**`,
`docs/**`) in a monospace field that never wraps a glob (a long one scrolls sideways) and
grows with its lines. Spaces around a line, blank lines and repeated globs are dropped, and a
glob is stored in its normal form (`src/store/` becomes `src/store/**`). As you type, a line
under the field names each bad line ("Line 3: invalid glob "src/[": has an unclosed [.");
the save checks every rule again, so without JavaScript it works the same. A refused save
names the list and the line ("Not saved: High-risk line 3: invalid glob "src/[": …") and
keeps what you typed: in place the field is left as it was, and the no-script **Save**
shows the section again as you typed it, with the reason on the row, and saves nothing in
that section. **View JSON** under the lists shows, read-only, the value the row would save, and follows
your edits as you make them (the same checks as a save, saving nothing); while a field holds
something a save would refuse, it shows why instead. Copy it elsewhere if you like (its
shape is in [Configuration](configuration.md)). **Test a path** takes one path
(`src/store/tasks.rs`) and says, as you type, which tier it would take and why: "High risk:
matched src/store/** (your high list)", "Low risk: matched **/*.{md,rst} (preset docs, low
list)" or "High risk: no glob matched; the default is high". It asks the engine's own
matcher, so it cannot disagree with auto-merge, and it is never saved. **What this covers**
lists each chosen preset with its default and its high and low globs, then the row's own
lists, and follows your edits too. In the presets picker each built-in preset's description
ends with how many globs it adds ("… · 14 high, 6 low"). It works the same on your defaults
and on a project's overrides.

**Your presets.** Auto-merge presets (`delivery.auto_merge_presets`) are edited the same way:
one group per preset (**Name**, **Description**, **Default for unmatched paths**, then its
high- and low-risk paths, one glob per line), and an empty group at the end. Type a name in
the empty group to add a preset; clear a preset's name to remove it. A name is lowercase
letters, digits, `-` and `_`; a refused save names the preset and the line ("Preset mine
high-risk line 2: invalid glob …").

**Pull request labels.** `delivery.pr_labels` is a **Mode** (Shadow: record the labels it
would apply; Live: create and reconcile labels, which needs Issues: write) and **Label
names**, one `key = Name` per line (`feature = type: feature`). A key you do not list keeps
its default name, which is the key itself; the keys are `axle`, `feature`, `bug`,
`performance`, `refactor`, `docs`, `tests`, `chore`, `ci`, `build`, `security`, `breaking`,
`release`, `revert`, `dependencies`, `risk:high`, `risk:low`, `stacked`, `auto-merged`,
`dequeued` and `agent` (which
renames the prefix of `agent:<harness>`). As you type, a line under the field names an
unknown key, a line without `=`, an empty name or a key given twice; the save checks again
and names the line ("Label names line 3: unknown label key "feat"").

A project's settings do not repeat the project's [delivery stages](delivery.md): it links to
the Delivery section of [that project's page](#a-projects-page), where they are set.

### GitHub tokens moved

GitHub tokens are no longer set here: they moved to [Tokens › GitHub](#github-tokens). The
place they used to be (`/ui/settings#github-credentials`) says so in one line and links
there, so the **More…** of `review.request_as` and old bookmarks still lead to them.

| Key | Values (built-in default first) | What it does |
|---|---|---|
| `ui.default_view` | page: board, needs you, inbox, tasks; layout: full, compact; project or all | Where `/ui` lands (inbox opens Activity, tasks its Finished tasks, needs you Home's Needs you), on that project when it still exists, and the board's card layout until you pick one. Your defaults only. |
| `ui.theme` | system, light, dark | The colour theme of every page. Your defaults only. |
| `ui.board_column_cap` | 4 to 50, default 12 | Cards a board column shows before **Show N more** (not the Done column, which has its own limit, nor the delivery stage columns, which show every card; the Shipping column is capped). A project's value applies on its filtered board. |
| `ui.board_delivery_layout` | single, stages | Work in delivery on the board: one **Shipping** column whose cards are tagged with what they wait on (single), or one column per delivery stage (stages). A project's value applies on its filtered board. |
| `ui.usage_display` | both, tokens, cost; currency USD | What a task page's usage line shows. Prices are in US dollars, the only currency for now. |
| `review.max_rounds` | 1 to 20, default 5 | Review rounds (commits the reviewer reviewed) on one pull request; Axle posts `review.request_message` for each round after the first. At the cap Axle stops requesting reviews, posts one note on the PR, never auto-completes the task, and the task shows in Needs you as "Review cap reached" until you raise it above the count. Disabled while `review.request_as` is `none`; the saved cap is retained. |
| `review.first_round_wait` | 1 to 240 minutes, default 15 | How long the reviewer has for its own first round after a pull request is opened or marked ready, while CI is not failing; then Axle requests round 1. A reply from the reviewer that is no review (a setup message, a usage limit, an error) makes Axle request it at once. Disabled while `review.request_as` is `none`. |
| `review.request_message` | text, default `@codex review` | The comment Axle posts to ask for a review round (`@coderabbitai review`, `/gemini review`, …); Axle adds a line saying it asked on your behalf, with the round and head, and a hidden marker it recognises its requests by. Disabled while `review.request_as` is `none`; the saved message is retained. |
| `review.request_as` | GitHub App, Your own token (PAT), Nobody: don't request reviews | Who posts the request, or `none` to turn off outbound review requests and prompts to post them. Review observation and the clean-review and resolved-thread auto-complete checks remain active. The label's tooltip says why some review bots, Codex among them, ignore requests posted by an app or bot account; posting with your own token makes them answer. Without a token of yours the App posts and the comment says so. |
| `review.reviewer_login` | a GitHub login, default `chatgpt-codex-connector[bot]` | The account whose reviews count as rounds and answer a request; others' do not. Disabled while `review.request_as` is `none`; the saved login is retained. |
| `review.blocking_severity` | P2, P1, P3 | Review findings at this severity or worse (P1 is worse than P2) must be fixed before merge; agents file the rest as follow-up subtasks. The task page splits a PR's open findings into blocking and not blocking by it. |
| `review.local` | on, off (default on) | Review locally before pushing: agents review their own diff before each push of a pull request branch and fix what it finds, when the reviewer's subscription has headroom. |
| `review.local_rounds` | 1 to 5, default 2 | Most local review rounds before a push; agents stop early once a round finds nothing at the blocking severity or worse. They do not count toward `review.max_rounds`. |
| `review.local_reviewer` | Auto, Codex, Claude | Who reviews locally. Auto uses the other vendor when this machine has a reading for it under `work.autonomy_limit_percent`, else the agent's own. |
| `review.source` | GitHub, Local, Either | Where a pull request's review may come from: the reviewer account only, a local review job for every head, or the reviewer account first and then a review job. |
| `guardrails.enforce` | Off: record results only, Warn: complete and note it, Block: refuse task_complete | What `task_complete` does when the task's pushed head has no passing or overridden [`axl check`](guardrails.md) result. Listed under Review. |
| `delivery.auto_complete` | on, off | The delivery engine completes a `claimed` task by itself once its PR's head has passing CI, a review and no unresolved review threads, or once the PR is merged (a `blocked` task too), completes an `open`, `claimed`, `blocked` or `review` task whose delivery already reached the last stage with no PR open, and sends a `delivering` task back to its owner when a later review leaves new findings before merge. See [Auto-complete](delivery.md#auto-complete). |
| `delivery.allow_ui_merge` | off, on | Show **Merge PR** on the task page (needs a write credential: the GitHub App, a stored merge token or `AXL_GITHUB_MERGE_TOKEN`). It can be pressed only for a ready PR: CI passing, mergeable and clean (or `blocked` with passing CI and no review blockers), not a draft, no open finding at or above `review.blocking_severity`, and not stacked on another PR's branch. For a blocked PR, the page says GitHub may still queue or reject the request under branch rules. On a branch with a merge queue it adds the PR to the queue. |
| `delivery.retarget_stacked` | on, off; default on | After a parent PR merges, let the delivery engine retarget its open stacked children to the parent's base (needs a write credential: the GitHub App, a stored merge token or `AXL_GITHUB_MERGE_TOKEN`). Off, or without a write credential: the child task gets a `gh pr edit` command. |
| `delivery.register_stacks` | on, off; default on | Let the delivery engine register a chain of open stacked PRs (each based on the one below, down to the default branch) as a GitHub stack: create it, add to it, or unstack one that no longer matches. Needs a write credential with Pull requests: write; without one the task gets the `gh stack` commands. See [GitHub stacks](delivery.md#github-stacks). |
| `delivery.auto_restack` | Off, Shadow: record what it would restack, On: restack when it applies cleanly; default shadow | When a stacked parent PR is force-pushed, rebase a child onto its new head with the write credential if the child's own commits touch none of the paths the rewrite changed (on), or record what it would do on the Engine page (shadow); otherwise the restack note. See [Auto-restack](delivery.md#auto-restack). |
| `delivery.engine_rules` | rule=owner pairs; default none | Whether the delivery engine acts for an embedder's own rule: **engine** (it acts) or **shadow** (it records what it would do; the default). Built-in rules always run on the engine and an entry for one is ignored; **poller**, a word from before the old GitHub poller was removed, reads as shadow. Enter pairs such as `acme.ping=engine`; rule ids are on the Engine page. |
| `delivery.write_credential` | app, pat; default app | Which GitHub credential writes and merges in the project's repository. **app** uses the GitHub App where it is installed, else a token; **pat** always uses a token (a stored merge token or `AXL_GITHUB_MERGE_TOKEN`), for branch rules that let only named people merge. When projects share a repository, **pat** in any of them wins. See [GitHub credentials](delivery.md#github-credentials). |
| `delivery.github_budget_percent` | 1 to 100; default 60 | GitHub budget share: the percent of each GitHub credential's rate budget the delivery engine may spend per rate-limit window. Projects whose repositories share a credential share its budget, and the lowest value among them applies. A change applies from the engine's next request. See [GitHub budget share](configuration.md#github-budget-share). |
| `delivery.auto_merge` | Off, Shadow: record what it would merge, On: merge when every gate passes; default off | Auto-merge: merge a PR by itself once every gate passes (on), or record what it would merge (shadow). See [Auto-merge](delivery.md#auto-merge). |
| `delivery.auto_merge_tiers` | JSON `{"presets": [names], "high": [globs], "low": [globs], "default": "high" or "low"}` | Auto-merge: which changed paths make a PR high or low risk; a high glob wins over a low one, other paths take the default, at most 200 globs per list. Presets merge in their globs (the strictest default wins). Edited as lists, see [Lists of globs](#lists-of-globs). |
| `delivery.auto_merge_presets` | JSON `{"<name>": {"description", "high", "low", "default"}}` | Auto-merge: your own presets, named `custom:<name>` in risk tiers. Edited as one group of fields per preset, see [Your presets](#lists-of-globs). Your defaults only. |
| `delivery.pr_labels` | JSON `{"mode": "shadow" or "live", "names": {key: name}}` | Pull request labels: record the labels Axle would apply (shadow) or create and reconcile them (live, needs Issues: write), with optional names of your own. Edited as a mode and `key = Name` lines, see [Pull request labels](#lists-of-globs). |
| `delivery.pr_checklist` | on, off; default on | Keep a verification checklist in each linked PR's body, between Axle's markers. Cosmetic; off leaves PR bodies alone. See [Verification checklist](delivery.md#verification-checklist). |
| `delivery.pr_checklist_items` | JSON list, default none | Your own items for the verification checklist, after Axle's; ticks people make on the PR are kept, except on an item whose `check` names an extension, which only that extension ticks. Edited as JSON in one text box. See [Extra items](delivery.md#extra-items). |
| `delivery.auto_merge_release_prs` | off, on | Auto-merge: let it merge release PRs too. |
| `delivery.triage_unlinked_prs` | off, on | Open a triage task for each open PR no task holds. |
| `delivery.auto_merge_paused` | off, on | Auto-merge: stop it in every project at once. Your defaults only. |
| `delivery.auto_merge_guard` | off, warn, pause | Auto-merge: what the follow-up guard does when the follow-up rate is too high ([the guard](delivery.md#the-follow-up-guard)). |
| `delivery.auto_merge_guard_rate` | 1–1000 | Auto-merge: the guard's threshold, follow-ups per 1,000 merges. |
| `delivery.auto_merge_guard_min_merges` | 5–1000 | Auto-merge: the fewest merges the guard judges. |
| `work.auto_start_peer_requests` | off, on | Peers' work requests start without your approval and are routed at once. The **Wake-ups** section of a project's page shows it and links here. |
| `work.quiet_hours` | none; ranges like `22:00-07:00` (at most 8), plus "still wake agents for your own mail" | No wake-ups inside the ranges, in the server's local time (see [configuration](configuration.md#settings-in-the-database)). Work that would have been routed waits in the queue and is placed when the hours end. With "your own mail" on, your posts, messages, replies, plan decisions, **Start now** and approved requests still wake agents. |
| `work.schedules` | JSON `{"<name>": {"title", "body", "when", "if_open", "start_now", "priority", "job"}}`; default none | Recurring tasks, in the server's local time. `when` is a preset (`daily 09:00`, `weekly mon 09:00`, `monthly 1 09:00`, days 1 to 28) or a 5-field cron expression (`minute hour day-of-month month day-of-week`, with `*`, lists, ranges, `/n` steps, and month and weekday names). `if_open`: `skip` (default) or `stack`; `start_now` routes the task at once; `priority` defaults to normal. Only `title` and `when` are required. Slots missed while the server was down make one task; across a daylight-saving change a run can be an hour off. Edited as one group of fields per schedule, plus an empty group that adds one; clearing a name removes it. Each group's **Repeats** picks every day, every week (with a weekday) or every month (with a day, 1 to 28), each at a time, or **Advanced: cron expression**, which shows a cron field instead; only the fields the choice uses show. A **Next run** line under it gives the next slot in the server's time zone, recomputed as you edit; a `when` that does not parse shows why there instead, and the save is refused. In a project with standing jobs, **Standing job** picks the job that owns the schedule's tasks (default **None**); a job name the project does not have is refused. The leader creates each due task within a minute (`skip` waits while the last run is open, then creates one). |
| `work.triggers` | JSON `{"<name>": {"on", "title", "body", "key", "where", "contains", "pick", "priority", "job"}}`; default none | [Event triggers](configuration.md#event-triggers): rules that turn an event POSTed to the project's [task hook](delivery.md#task-hook) into a plan-first task, at most 20. Only `on: webhook` rules act for now. Edited as JSON in one text box; a rule that breaks its rules (an unknown field, a pointer without a leading `/`, `urgent`) is refused with the reason. |
| `work.wake_on_new_task` | on, off | A new open task that nobody is routed to wakes the live sessions that may claim it, except the creator's: the one with the most subscription headroom first, the others if it has not claimed within 2 minutes (busy ones when their turn ends); the first claim wins. Off: agents find it by pull. See [new tasks](concepts.md#new-tasks). |
| `work.require_plan_default` | off, on | Tasks an agent creates without saying whether they need a plan get the plan gate (subtasks and work requests too), except the steps the holder of a task whose plan you approved creates under it: they are covered by that approval. An explicit `requires_plan` always wins, and the New task form always sends its **Plan first** box. |
| `work.planning_model` | `harness = model` lines; default none (best everywhere) | The model a plan-gated task's plan is written on, per harness, in a subagent: `best` or no line uses the best model the machine reports (claude-code: the highest of `mythos`, `fable`, `opus`, `sonnet`, `haiku`, else `fable`; codex: the app-server's default; otherwise the agent's most capable model). An unknown harness is refused by its line. Under the editor, the models each machine reported, one line per host and harness, the default marked "(default)" and a Claude alias with the model it maps to. See [configuration](configuration.md#settings-in-the-database). |
| `work.stall_minutes` | 5 to 240, default 30 | Minutes without activity before a subagent or a claimed task shows in Needs you as **Stalled**. |
| `work.stall_release_hours` | 0 to 720, default 24 | Hours a holder may go without a tool call before Axle releases its blocked task (or its review or delivering task whose PR conflicts or fails CI). Never a task waiting on you or another task, never unpushed work; 0 turns it off. See [stale holders](configuration.md#stale-holders). |
| `work.share_followups` | on, off | A fix a task's PR needs (review, CI, conflict, restack) becomes a subtask any eligible agent may claim, once the PR holds all of the task's work and its owner has been away for the grace below. See [follow-ups](delivery.md#follow-ups-any-agent-can-claim). |
| `work.followup_owner_grace` | 1 to 240, default 5 | Minutes a task's owner may be busy, quiet or offline before such a fix becomes a follow-up subtask. |
| `work.autonomy` | off, resume, pickup, chain | Whether Axle keeps the project's agents working on their own: **resume** wakes an idle agent holding an unfinished task and, after the nudges below with no progress, blocks the task on you; **pickup** also routes the next open task (highest priority first) that has sat unclaimed to an idle agent holding nothing; **chain** also hands an agent the next task as soon as it finishes one. See [autonomy](concepts.md#autonomy). |
| `work.autonomy_idle_minutes` | 5 to 240, default 15 | Minutes an agent must be idle before autonomy nudges it or routes it a task. |
| `work.autonomy_max_nudges` | 1 to 10, default 3 | Nudges without progress (a status change, declared paths or a push to its PR) after which the task shows in Needs you; autonomy keeps nudging it. |
| `work.autonomy_limit_percent` | 50 to 100, default 80 | A subscription account at or above this share of its 5-hour or weekly limit gets no autonomous wake until that window resets. |
| `work.claim_over_limit` | warn, refuse; default warn | What `task_claim` with `next: true` does for a caller whose account is at the limit above: warn (claim it and say so) or refuse (claim nothing). Claiming by id only ever warns. |
| `work.autonomy_daily_budget` | 1 to 10000 US dollars, default 20 | API-billed usage of the project today (from midnight, server time) above which autonomy stops waking its API-key sessions. |
| `work.autonomy_daily_budget_all` | 0 to 100000 US dollars, default 0 (none) | The same across all projects. Your defaults only. |
| `work.max_parallel_builds` | 1 to 16, default 3 | Most builds one session is given at once (queued work, pickup and chain use the [router’s live-claim count](concepts.md#wake-ups), which exempts idle coordinator parents), and autonomy's busy-session limit per machine. A task's size or capability fit never changes it. A task that needs a plan skips it. |
| `work.max_parallel_plans` | 1 to 16, default 2 | Most plans one session drafts (live `planning` leases; submitted ones do not count) and is still given a task that needs a plan; the router picks the session drafting the fewest. |
| `tasks.duplicate_min_score` | 0 to 1, default 0.5 | Lowest score at which a new task's `possible_duplicates` lists a look-alike task. |
| `done.auto_ack_days` | 0 to 90, default 7 (0 is off) | Days before finished work leaves the Done column on its own, by each task's own project. Replaces `AXL_DONE_AUTO_ACK_DAYS`. |
| `needs_you.min_importance` | high, normal, urgent | The least important mail that makes a Needs you card, by the sending project (your default for mail with no project). A question with quick replies shows whatever its importance. Axle's own notes to a task's agent (PR conflict, CI failing, back to claimed, review findings) never make a card: they stay in the thread and wake the agent. |
| `needs_you.escalate_after_hours` | 0 to 168, default 6 (0 is at once) | Hours an agent-side problem (CI failing, PR closed unmerged, Merged elsewhere, PR conflict, PR overlap, a review of an agent's task) lasts before Needs you shows it. Decisions always show at once. See [Decisions and problems](#decisions-and-problems). |
| `needs_you.conflict_after_hours` | 0 to 168, default 6 (0 is never) | PR conflicts and overlaps: hours a claimed or delivering task's open PR may conflict with its base, or two open PRs may change the same files, before Needs you shows **PR conflict** or **PR overlap**. Only when set for the project or as your default; otherwise they follow `needs_you.escalate_after_hours`. |
| `needs_you.question_stale_days` | never, 3, 5, 7 or 14 days; default never | Marks an unanswered human question stale in Needs you. It does not send a reminder or resolve the task. |
| `handoff.enabled` | off, on | [Session handoff](concepts.md#session-handoff): Axle asks a session to write a handoff and continues in a fresh one when its context fills or it finishes a task. The **Hand off** button, and an agent that starts one because you asked it to, work either way. With `handoff.on_context` it also lets an agent start one itself when its context is full. |
| `handoff.context_percent` | 40 to 90, default 70 | How full a session's context is, in percent, before Axle asks for a handoff; below the harness's own auto-compaction. |
| `handoff.on_context` | on, off | Ask for a handoff when the context reaches `handoff.context_percent`; with `handoff.enabled`, also let an agent start one itself for a full context (`reason: "context"`, refused below 40%). |
| `handoff.on_task_done` | off, on | Ask for a handoff when a session finishes a task and holds no other; only where herdr or tmux can clear the session in place. |
| `handoff.driver` | herdr, tmux (unverified), Nothing: I type /clear | What clears a session in place after its handoff is saved: herdr; tmux as well (opt-in, unverified); or nothing, and Axle asks you to type `/clear`. Any doubt (the pane holds another session, is blocked, the driver fails) also falls back to you. |

The `ui.*`, `review.*`, `delivery.auto_complete`, `delivery.allow_ui_merge`,
`delivery.retarget_stacked`, `delivery.register_stacks`, `delivery.write_credential`,
`delivery.engine_rules`, the `delivery.auto_merge*` keys,
`work.auto_start_peer_requests`,
`work.quiet_hours`, `work.require_plan_default`, `work.planning_model`, `work.wake_on_new_task`, `work.stall_minutes`,
`work.stall_release_hours`, `work.share_followups`, `work.followup_owner_grace`, the `work.autonomy*`
keys, `done.auto_ack_days`, `needs_you.min_importance`, `needs_you.escalate_after_hours`,
`needs_you.conflict_after_hours`, `work.schedules` and
`handoff.*` keys work now
(the review keys partly through the agents' rules: the server counts rounds and sorts findings,
agents stop at the cap and fix or file findings). A key that is stored but not yet acted on is
marked "takes effect in a later release" and changes nothing until then.

## Keyboard

| Key | Action |
|---|---|
| `j` / `k` | Move the selection down or up through cards, rows and messages |
| `Enter` | Expand the selected item |
| `⌘K` / `Ctrl+K` | Open or close [Search or jump](#search-or-jump) |
| `/` | Focus the filter box |
| `Esc` | Leave the filter box, or close the Key |
| `Cmd+Enter` / `Ctrl+Enter` | In any message box, send the form (plain `Enter` adds a new line) |

The filter narrows the current page to items whose text matches.

## Live updates

The UI keeps one server-sent events connection open (`/ui/live`). When a task or message
changes, the affected cards, columns, counts and Needs you strip re-render in place; mail
you archive elsewhere disappears from open pages. An idle stream re-checks every 30 seconds
that you are still signed in.

## Caching and compression

Pages and assets are sent gzip or brotli compressed when the browser asks for it; the live
stream never is, so each update arrives as it happens. Pages link the stylesheet and scripts
by a content-hashed name (`/ui/static/app.<hash>.css`), cached for a year as `immutable`: a
page load fetches them once, and a new release links new names. The plain names
(`/ui/static/app.css`) still work for bookmarks and pages from an older server, revalidated
on every use (`no-cache` with an `ETag`, so an unchanged file costs a `304`).

## On a phone

At phone width the Needs you rows wrap onto two lines and the board's columns scroll sideways.

<img src="images/board-mobile.webp" width="390" alt="The board on a 390 pixel wide phone screen: the two-row top bar, the Board title, the Needs you summary, the filter row, then the first board column with the next ones scrolling sideways.">
