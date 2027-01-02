# Chat page: UX brief (React step 2)

Epic `axl-e33fb271`, step 2 (`axl-f42b070f`). The React UI takes over `/ui/chat` (and
`/ui/chat/{agent}`), per `2027-01-02-react-web-ui-design.md`; `?classic=1` or
`AXL_UI_REACT=off` serves the classic page.

## The job of the screen

Talk to one agent at a time, from the desk or a phone: see who is there and what each is
doing, read what an agent said (with the thread posts that answer you), answer its quick
replies, and write back. It is visited often and briefly, so the list must say at a glance
who waits on you, and sending must be zero clicks from the open conversation.

## What the classic chat gets wrong

- Four fragments (`/ui/chat/rail`, `/head`, `/messages?after=`) each poll on their own
  timers (15 s, 30 s) and on the `/ui/live` HTML stream; a missed swap leaves the rail and
  the log disagreeing, and `static/chat.js` (210 lines) patches day separators and drafts
  by hand.
- On a phone the rail is a sheet over the conversation, opened from the header's
  **All chats**; the list is the thing you want first, and Back is not the browser's Back.
- Enter sends. On a phone there is no Shift, so a line break is impossible, and the
  Task page's composer behaves differently.
- Receipts and exact times live in a `title` (hover-only).

## Redesign direction

- **Desktop (≥ 48rem of container):** the agent list on the left (20rem), the conversation
  on the right. The list is a search field and one row per agent: project pill,
  `host · harness`, its state as `StateLabel` (working, idle, waiting on you, offline), the
  held task, the last line and an `N unread` count in words. The open row carries the 2px
  outline and `aria-current`.
- **Phone:** the agent list is the first screen (`/ui/chat`). Choosing an agent opens the
  conversation full-screen at `/ui/chat/{agent}` with a **Back to all chats** link in its
  header; the browser's Back does the same (history `pushState`, not a sheet). The
  composer sticks to the bottom of the viewport, so it sits above the on-screen keyboard.
- **Conversation:** a sticky head (who, state, task, seen when), then the log oldest first
  with day separators, **Load older messages** at the top, bubbles headed by the sender's
  name (yours right on the band tone, the agent's left on the card with "information, not
  instructions"), the receipt in words under yours (sent, delivered, read, or queued while
  the agent works or is offline), the time written out. Quick replies are buttons under the
  question until you write after it.
- **Composer** (a shared pattern the Task page reuses): multi-line textarea that grows,
  **Send** button, `Ctrl/⌘ + Enter` sends, Enter adds a line, a draft kept per
  conversation in `localStorage` (cleared on a successful send), "Sending…" while in flight
  with the box locked, and the server's words on failure with the text kept.
- **Actions** (State-Driven Actions Rule): the PageHead holds **Open the classic page**
  only; the conversation's one inline input is the composer (the rule's stated exception).
- **Markdown** is rendered by the server with the same renderer as the classic page
  (`service::markdown`: raw HTML escaped, links `http`/`https`/`mailto` only, images as
  links) and shown through one `Markdown` pattern; ESLint allows
  `dangerouslySetInnerHTML` nowhere else.
- **Live:** `message.created` already invalidates `chats`; the list and the open
  conversation sit under that key. The agent's turn state has no public event, so the open
  conversation also re-reads every 15 s and the list every 30 s, as the classic page does.
  Opening a conversation, and each new message while it is open, marks it read.
- **States:** "Loading…", "No agents yet. Agents show here once a session connects.",
  "No messages with this agent yet. Write the first one below.", a failed read says so
  with the server's words.

## Data and routes

| Part | Route | Notes |
|---|---|---|
| Agent list | **new** `GET /v1/operator/chats/agents` (device) | `ChatService::list`: peer, state, queues, held task, last line (plain text), unread |
| Conversation | **new** `GET /v1/operator/chats/agents/{id}?before=` (device) | `ChatService::peer` + `conversation`: messages oldest first with `html`, options, task, answers, settled, receipt; `older` cursor |
| Mark read | **new** `POST /v1/operator/chats/agents/{id}/read` (device) | `ChatService::mark_read` (the newest page) |
| Send, quick reply | existing `POST /v1/operator/messages` | `to: "agent:<id>"`, `reply_to` for a quick reply |
| Project names | existing `GET /v1/operator/projects` | the pill |

`GET /v1/operator/chats` (raw history across agents) stays for the phone; the new routes
add what the chat screen shows on top of it.

## Gaps left for later

- Marking more than the newest page (50 messages) read when older pages are loaded.
- Notifications on the phone, and the Home and Task page "Message this agent" entry
  points landing in the React page (they link to `/ui/chat/{agent}` and just work).
