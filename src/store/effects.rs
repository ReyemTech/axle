//! Shared durable side-effect scheduling metadata. Handler payloads remain in domain tables.
use time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewQueuedEffect {
    pub id: Uuid,
    pub kind: String,
    pub effect_key: String,
    pub payload_ref: String,
    pub max_attempts: i64,
    pub next_attempt_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedEffect {
    pub id: Uuid,
    pub kind: String,
    pub effect_key: String,
    pub payload_ref: String,
    pub state: String,
    pub attempts: i64,
    pub max_attempts: i64,
    pub next_attempt_at: OffsetDateTime,
    pub lease_token: Option<Uuid>,
    pub lease_until: Option<OffsetDateTime>,
    pub last_error_class: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectClaim {
    pub now: OffsetDateTime,
    pub lease: Duration,
    pub limit: u32,
}

/// A completion or retry is accepted only while its token still owns a live lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectSettlement {
    pub id: Uuid,
    pub lease_token: Uuid,
    pub now: OffsetDateTime,
    pub next_attempt_at: Option<OffsetDateTime>,
    pub error_class: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectRenewal {
    pub id: Uuid,
    pub lease_token: Uuid,
    pub now: OffsetDateTime,
    pub lease_until: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StuckEffectsQuery {
    pub now: OffsetDateTime,
    pub limit: u32,
}
