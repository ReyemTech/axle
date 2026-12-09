# Hermes Inbox Cursor

Hermes receives Axle mail through one `pre_llm_call` hook per turn. Keep a private cursor for
each stable Hermes session so each turn can fetch the next unread inbox page instead of
re-reading only the first 100 items.

`GET /v1/inbox/summary` accepts an optional `after=<message-id>`. The store orders by a
recipient delivery sequence assigned only after an inbox row is visible. This order differs
from message creation sequence: task-thread messages can become eligible later, and concurrent
PostgreSQL inserts can commit out of message-sequence order. A per-scope counter row serializes
inbox reads while each page assigns sequence numbers to at most 1000 visible rows and reads its
page in the same transaction. Unsequenced rows remain out of the result until a later
poll assigns them after the checkpoint. The cursor resolves only when the ID belongs to the
request's scope and recipient; an unknown or foreign cursor restarts at the first inbox
message.

Hermes persists the last contiguous item actually included in hook output, in a private file
beside its stable session record. The normal page and the high/urgent bypass query use the same
cursor. High/urgent messages beyond the normal page may be surfaced early, but they do not
advance the cursor past ordinary messages that have not been emitted. Output-budget truncation
also stops advancement at the first fetched item that was not included. The existing surfaced
message record suppresses early high/urgent items until the contiguous cursor catches up.

Tests cover recipient and scope isolation in the shared store matrix, the HTTP `after` query,
and a Hermes inbox larger than 100 messages with output truncation and high-priority messages
beyond the first page.
