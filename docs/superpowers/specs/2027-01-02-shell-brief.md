# React UI step 1: the shell (brief)

Task `axl-b2cd5f05`, epic `axl-e33fb271` (`2027-01-02-react-web-ui-design.md`, step 1).

## The classic shell today

One navy bar on every page (`templates/components/topbar.html`, `static/app.js`): the logo,
the project scope picker, six tabs (Needs you, Backlog and Chat with counts), **More** (a
native `<details>` with Insights, Admin and Log out), **Search or jump** (`⌘K`), a **Filter
this page** box, the pulse counts (live, blocked, need you) and the Wake-ups toggle. Counts
arrive as rendered HTML over `/ui/live`; the palette is a native `<dialog>` fed by htmx.

What is wrong with it:
- **It does not fit a phone.** Nine controls in one row wrap into three lines at 390px; the
  picker's list is a desktop popover; More is a disclosure that pushes the page down.
- **Native widgets** (`<details>`, `<dialog>`, a `<select>` fallback) look different in every
  browser and cannot carry the tokens or the 44px touch targets.
- **Counts as HTML pushes**: a second render path (the pulse) beside the pages' own data.
- **Theme and density live far away**: theme only on Settings, density only on the Board.

## The redesign direction

One `Shell` pattern that every React page uses; the same data path as the pages.
- **Top bar, left to right:** the logo, the **scope** button (`Scope: reyemtech › axle`, org
  muted), the six tabs with their counts, **More** (a menu: Insights, Admin, Log out),
  **Search or jump** with its key, the **counters**, and **Display** (theme and density).
- **Scope** opens the project picker's list (the same `projectOption` labels and groups as
  `ProjectPicker`, with **All projects** first) in a dialog; choosing switches at once through
  the classic `POST /ui/scope`, so the cookie the classic pages read stays the one truth.
- **Counters are words**, each beside its signal glyph: `3 need you`, `2 blocked`, `5 unread`.
  Zero is quiet, more is loud (danger or warn text), never colour alone.
- **Display** offers only the switches that change something (State-Driven Actions): "Use the
  dark theme", "Follow the system theme", "Use compact density". Theme writes the owner's
  `ui.theme` setting (as Settings does), density the `axl_density` cookie (as the Board does);
  `<html>` changes at once.
- **Live data**: one `EventStream` on `/ui/api/v1/operator/events` invalidates TanStack Query
  caches by the design doc's event-to-query table, batched at 250 ms. It reconnects with
  backoff (the browser resends `Last-Event-ID`; a reconnect re-reads everything). When the
  session ends (logout) it goes to `/ui/login`.
- **Signed out / no data:** a page that cannot read its data (no session, or the preview
  without a token) shows one "Not signed in" panel in place of the page, saying why and what
  to do, not a page of errors.
- **Palette** (`⌘K`): pages, **Switch scope**, tasks by title (`tasks?title=`) and a task id
  jump. Arrow keys, `Enter` opens (the first from the field), `Esc` closes and returns focus.

## Phone (360 to 430px)

- Below 1024px the bar is one 44px row: logo, **Search or jump**, **Menu**. **Menu** opens a sheet (a bottom sheet, up to 85% of the screen)
  with the scope, every page (the counts beside Needs you, Backlog, Chat), Display and Log out.
- **The counters stay visible**: a second thin row under the bar, the three counts in words,
  each a link (Needs you, Board, Chat).
- **Scope goes full screen:** the picker dialog covers the screen, its search field at the
  top and the list scrolling under it.
- **The palette works with the on-screen keyboard:** full screen, field at the top (the
  keyboard covers the bottom, never the field or the first results), `enterkeyhint="go"`,
  the list scrolls in what is left, and **Close** is a labelled button at the top.

## Counters and their sources

| Counter | Source | Links to |
|---|---|---|
| `N need you` | `GET needs`: the number of cards | Needs you |
| `N blocked` | `GET stats`: `tasks.blocked` | Board |
| `N unread` | `GET stats`: `unread` | Chat |
| Backlog tab's quiet count | `GET stats`: `tasks.backlog` | Backlog |

Dropped from the classic pulse: **live** sessions and **autonomy held** (no operator route
yet); the Wake-ups toggle stays on the classic bar for now.

## Keyboard shortcuts kept

`g` then `h n b l a c u m e p t s` (Home, Needs you, Board, Backlog, Activity, Chat, Usage,
Metrics, Engine, Projects, Tokens, Settings) within 1.5 s; `⌘K` / `Ctrl K` Search or jump;
`?` the shortcut list; `Esc` closes a dialog or menu. They wait while you type in a field
and while a dialog is open. Not in the shell: `/` (the React pages have no filter box yet),
`j` `k` and `⌘ Enter` (list and form keys; they come with the pages that have lists).
