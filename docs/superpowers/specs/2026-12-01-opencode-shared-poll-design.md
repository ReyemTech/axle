# OpenCode shared turn-state poll — design

Status: approved (2026-12-01). Follow-up to OpenCode wake support.

## Problem

The bridge maps many OpenCode chats into separate Axle sessions. Each mapped chat currently
runs a one-second watcher that starts `opencode api GET /api/session/active`. The endpoint
returns the active sessions for the whole OpenCode server, so the same response is fetched
once per chat.

## Decision

Poll `/api/session/active` once per bridge while at least one native chat is active. Parse the
response into a set of active OpenCode session IDs and publish each successful snapshot to
the per-chat watchers. A watcher treats its own ID as busy when it appears in the set and
idle otherwise, then continues reporting that state through its own Axle session.

Keep per-chat wake listeners and prompt delivery unchanged. Those paths may make an
on-demand API call when they need a current state to choose queue or steer. Preserve the
one-second observation interval, 10-minute native idle window, per-chat turn report cadence,
and fail-closed channel behavior. A failed shared poll retains the last active set but does
not publish it as a new turn observation; after three consecutive failures each watcher
reports `wake: none`. The next successful response resets the shared failure count.

Polling stops when no native chats are active, matching the existing idle cost behavior.
OpenCode documents `/api/session/active` as listing running sessions, with missing sessions
being idle. The server SSE endpoint is not used in this change.

## Scope

- One shared active-session poller in the OpenCode bridge task.
- Per-chat fanout and existing per-session `/v1/turn` reporting.
- OpenCode harness documentation.

No Axle server route or schema changes are needed.
