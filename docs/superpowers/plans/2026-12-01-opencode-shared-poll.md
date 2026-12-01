# OpenCode shared turn-state poll — plan

Approved plan for task `axl-1a2d27ce`, stacked on the OpenCode launcher task branch.

1. Parse `/api/session/active` into a set of all active native session IDs while retaining
   the existing single-ID parser used by adapter probes.
2. Start one bridge-wide poll loop. Skip API calls when no native chats are active, retain
   the last good set across failures, and publish each poll outcome to all chat watchers.
3. Replace each chat watcher's API request with a lookup in the shared snapshot. Keep the
   one-second interval, channel health threshold, report timestamp, retry cadence, and
   per-chat `/v1/turn` request.
4. Update the OpenCode harness guide to describe the shared poll and idle behavior.
5. Review the diff and run formatting and static checks.
