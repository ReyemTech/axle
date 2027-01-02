# React UI step 9: Home (brief)

Task `axl-97604b8b`, epic `axl-e33fb271` (`2027-01-02-react-web-ui-design.md`, step 9).
Fixes by design the owner bug `axl-3a09b10e` (the agent row's right column squeezed into a
narrow strip on wide rows).

## The job of Home

The glance view on the second screen: is anything waiting on me, who is working on what, and
what just finished. It links out for the acting: Needs you for decisions, the Task page for a
task, Chat for an agent.

## What the classic Home gets wrong

- **Agent rows are a fixed five-column grid** (`70px 1.1fr .9fr 2fr 80px`). The task column
  carries the task, its activity, "handles" and "skills served" lines; on a wide row with a
  long task or skill list the grid keeps every column, so the right-hand column (seen, and
  the handoff row under it) is squeezed into a strip a word wide (`axl-3a09b10e`).
- **Actions in content panels**: each agent row has Hand off / Cancel handoff and each Needs
  you row its primary action, Snooze and Dismiss. The State-Driven Actions Rule keeps
  actions in the PageHead; the rows link to where the action lives.
- **Native widgets**: stale agents hide behind a `<details>` ("Show N stale").
- **Two rendering paths** for the same facts (the htmx regions and the live pulse).

## Direction

- **PageHead**: "Home", a lede naming the scope, and the actions valid now: **Open Needs
  you** (primary while something waits on you), **Refresh**, **Open the classic page**; on a
  phone the primary plus **More actions**.
- **Attention**: one summary line in words from `needs` ("3 decisions wait on you · 2
  problems"), the first five decisions as rows (kind in words beside its glyph, title, how
  long), then **Open Needs you (N in all)**. Nothing to decide: "Nothing waits on you." The
  classic Stuck list's extra sources (blocked on another task, lease expired, autonomy held)
  stay on the classic page for now; the problem cards of `needs` are counted.
- **Agents**: live first, then stale behind a **Show N stale** toggle (a Button, not
  `<details>`). Each row is a **flex-wrap** block, never a grid of fixed columns:
  - line 1: presence in words (`live` / `stale`), `harness@host` in mono, the account
    (`· work`), the project, and "seen 2m ago" pushed to the end; each part keeps its
    natural width and the line wraps between parts, never inside a squeezed column;
  - line 2 (full width): the current task, linked, or "No task";
  - line 3 (full width, muted): "last activity 3m ago · Bash", "woken 5m ago · <task>",
    "skills served: …", each a wrapping phrase;
  - **Message this agent** is a link at the end of line 1.
  So a long task, a long skill list or a narrow screen only adds lines; no part ever gets
  narrower than its longest word.
- **Recent**: tasks done in the last two hours, newest first: the done glyph and word, the
  title (linked), the project, "by harness@host", the PR in words (linked, external-link
  icon beside the words), and how long ago. **Open Activity** links the full list.
- **States**: "Loading…" per section; a failed read says which section could not be read
  with the server's words; empty lists say what would be there.
- **Live**: `task.changed` re-reads agents and recent (and needs, as the shell already does);
  agents are re-read every 30 s too, since presence changes send no event.
- **Density target**: at 1440px the summary, five decisions and ten agent rows fit in the
  first screen, as the classic page's do.

## Phone (360 to 430px)

One column: Attention, Agents, Recent, stacked. An agent row's line 1 wraps onto two lines
(presence and agent, then project and seen); task and activity lines take the full width.
The PageHead keeps **Open Needs you** (or **Refresh** when nothing waits) and **More
actions**. Touch targets are 44px (the Button primitive).

## Data and routes

| Part | Route | Notes |
|---|---|---|
| Attention | `GET /v1/operator/needs` (exists) | decisions vs problems by `decision` |
| Agents | `GET /v1/operator/agents?project=` (**new**, teammate) | agents seen in 24 h, latest session: harness, host, project, account, live, seen, last activity and tool, current task, last wake, skills |
| Recent | `GET /v1/operator/recent?project=` (**new**, teammate) | done in the last 2 h (at most 8): title, project, owner, PR in words and URL, done at |
| Project names | `GET /v1/operator/projects` (exists) | |

Both new routes call `service::home` (new), which the classic Home now calls too: the
session read, one row per agent from its latest session (tools, wakes, runtime, skills),
each agent's current task (`held_by`), the recent list and the PR words.

## Left for later

Projects strip (counts by state, autonomy, delivery), the delivery-health line, the Stuck
sources beyond `needs`, handoff state and the Hand off action per agent, context fill and
"handles" (standing jobs). They stay on the classic Home (`?classic=1`).
