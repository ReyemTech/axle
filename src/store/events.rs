//! Outbox records read back for replay and cross-replica relay.

use time::OffsetDateTime;

/// One outbox row read for a replay.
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

/// One durable event row read from a scope's outbox relay.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxRow {
    pub seq: i64,
    pub kind: String,
    pub payload: serde_json::Value,
    /// When the row was written: an event sink's `occurred_at`.
    pub created_at: OffsetDateTime,
}

/// A relay's startup position and the recent rows visible in the same database snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxCursor {
    pub high_watermark: i64,
    pub recent: Vec<i64>,
}
