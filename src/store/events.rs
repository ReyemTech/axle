//! The event outbox, as read back for a replay.

use time::OffsetDateTime;

/// One outbox row: an event as it was published.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxEvent {
    /// The row's place in the outbox: a page's last `seq` is where the next page starts.
    pub seq: i64,
    /// The event's name (`Event::name`), which is also its SSE event name.
    pub kind: String,
    /// The event's fields, as `Event` serialises them.
    pub payload: serde_json::Value,
    pub created_at: OffsetDateTime,
}
