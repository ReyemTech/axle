//! Shared durable side-effect scheduling metadata. Handler payloads remain in domain tables.
use time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

/// The send-ledger key prefix of a manual action (`POST /v1/engine/actions`):
/// `manual:<Idempotency-Key>`. Its queued effect carries the same key.
pub const MANUAL_PREFIX: &str = "manual:";

/// Why an operator cannot retry a dead effect of `kind` keyed `effect_key`, or `None` when
/// it can. The store's retry guard (`retry_dead_effect`) refuses the same rows.
pub fn retry_refusal(kind: &str, effect_key: &str) -> Option<&'static str> {
    match kind {
        // A stopped sink resumes only when its owner approves the extension again.
        "event_sink" => Some("Approve again in Registry"),
        "plan_auto" => Some("automatic plan approval: approve the plan by hand instead"),
        "engine_send" if effect_key.starts_with(MANUAL_PREFIX) => {
            Some("one-shot manual send: press the action again instead")
        }
        _ => None,
    }
}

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

/// An automatic plan approval (`Store::approve_plan_auto`), applied in one transaction only
/// while the `plan_auto` job `effect` is still leased by `lease_token` (a Stop, or another
/// worker that recovered the job, wins otherwise), the task's declared paths are exactly
/// `declared` and its open mail to the owner is exactly `open_mail` (both what the gates
/// read), no settings change or config-file snapshot was recorded after
/// `settings_read_at`, and `transition`
/// applies (it carries the version, plan and owner guards). The job
/// is completed, and `wake` (the builder's wake) is queued as a pending wake, in the same
/// transaction.
#[derive(Debug, Clone)]
pub struct PlanAutoApproval {
    pub effect: Uuid,
    pub lease_token: Uuid,
    pub transition: crate::store::TransitionRequest,
    /// Sorted.
    pub declared: Vec<String>,
    /// Sorted.
    pub open_mail: Vec<crate::domain::MessageId>,
    pub wake: Option<crate::store::PendingWake>,
    /// When the gates read the settings: a settings change recorded after it means the
    /// policy may have changed, so the approval does not apply (`Changed`).
    pub settings_read_at: time::OffsetDateTime,
}

/// What `Store::approve_plan_auto` did.
#[derive(Debug, Clone)]
pub enum PlanAutoApproved {
    Approved(Box<crate::store::Transitioned>),
    /// The job is no longer this worker's: stopped, done or recovered by another worker.
    LeaseLost,
    /// The task, its paths or its open mail changed since the gates read them.
    Changed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_refusal_names_each_refused_kind() {
        assert!(retry_refusal("event_sink", "x").is_some());
        assert!(retry_refusal("plan_auto", "x").is_some());
        assert!(retry_refusal("engine_send", "manual:k1").is_some());
        assert_eq!(retry_refusal("engine_send", "ci_note:acme/web#1@abc"), None);
        assert_eq!(retry_refusal("test.delivery", "manual:k1"), None);
    }
}
