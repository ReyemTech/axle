//! Shared scheduling policy for durable side effects. Kind handlers remain domain-owned.
use std::sync::Arc;

use time::{Duration, OffsetDateTime};

use crate::store::{
    EffectClaim, EffectRenewal, EffectSettlement, NewQueuedEffect, QueuedEffect, Store, StoreError,
    StuckEffectsQuery,
};

pub struct EffectsService {
    store: Arc<dyn Store>,
}

impl EffectsService {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }

    pub async fn enqueue(&self, effect: &NewQueuedEffect) -> Result<bool, StoreError> {
        if effect.max_attempts <= 0 {
            return Err(StoreError::Conflict(
                "effect max_attempts must be positive".into(),
            ));
        }
        self.store.enqueue_effect(effect).await
    }

    pub async fn claim(
        &self,
        now: OffsetDateTime,
        lease: Duration,
        limit: u32,
    ) -> Result<Vec<QueuedEffect>, StoreError> {
        if lease <= Duration::ZERO || limit == 0 {
            return Err(StoreError::Conflict(
                "effect lease and claim limit must be positive".into(),
            ));
        }
        self.store
            .claim_effects(EffectClaim { now, lease, limit })
            .await
    }

    pub async fn hold(
        &self,
        item: &QueuedEffect,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        let token = item
            .lease_token
            .ok_or_else(|| StoreError::Conflict("effect has no active lease".into()))?;
        self.store
            .hold_effect(&EffectSettlement {
                id: item.id,
                lease_token: token,
                now,
                next_attempt_at: Some(until),
                error_class: None,
            })
            .await
    }

    pub async fn renew(
        &self,
        item: &QueuedEffect,
        now: OffsetDateTime,
        lease_until: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        let lease_token = item
            .lease_token
            .ok_or_else(|| StoreError::Conflict("effect has no active lease".into()))?;
        self.store
            .renew_effect(EffectRenewal {
                id: item.id,
                lease_token,
                now,
                lease_until,
            })
            .await
    }

    /// The caller authorizes and audits this operator action before invoking it.
    pub async fn retry_dead(
        &self,
        id: uuid::Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        self.store.retry_dead_effect(id, now).await
    }

    pub async fn list_stuck(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> Result<Vec<QueuedEffect>, StoreError> {
        if limit == 0 {
            return Err(StoreError::Conflict(
                "effect list limit must be positive".into(),
            ));
        }
        self.store
            .list_stuck_effects(StuckEffectsQuery {
                now,
                limit: limit.min(500),
            })
            .await
    }

    pub async fn complete(
        &self,
        item: &QueuedEffect,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        self.store
            .settle_effect(&EffectSettlement {
                id: item.id,
                lease_token: item
                    .lease_token
                    .ok_or_else(|| StoreError::Conflict("effect has no active lease".into()))?,
                now,
                next_attempt_at: None,
                error_class: None,
            })
            .await
    }

    pub async fn retry(
        &self,
        item: &QueuedEffect,
        now: OffsetDateTime,
        error_class: &str,
    ) -> Result<bool, StoreError> {
        let token = item
            .lease_token
            .ok_or_else(|| StoreError::Conflict("effect has no active lease".into()))?;
        // A failure remains a failure even on the last attempt: the store sees a retry
        // timestamp and atomically moves an exhausted row to `dead`.
        let next_attempt_at = Some(now + Self::backoff(item.attempts));
        self.store
            .settle_effect(&EffectSettlement {
                id: item.id,
                lease_token: token,
                now,
                next_attempt_at,
                error_class: Some(error_class.to_owned()),
            })
            .await
    }

    /// Exponential delay from 5 seconds, capped at 30 minutes.
    pub fn backoff(attempt: i64) -> Duration {
        let exponent = u32::try_from(attempt.saturating_sub(1).clamp(0, 9)).unwrap_or(0);
        Duration::seconds((5_i64 << exponent).min(1800))
    }
}
