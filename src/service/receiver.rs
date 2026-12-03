//! Receiver leases (harness adapters design, "Receiver lease"): which `axl watch` process,
//! if any, speaks for an idle session that its harness wakes from the inside (a monitor).
//!
//! The lease lives on the session row (`sessions.receiver_id`, `sessions.receiver_until`),
//! so it survives a server restart. The store's guarded write decides every claim, so of two
//! racing watchers exactly one wins.

use std::sync::Arc;

use async_trait::async_trait;
use time::OffsetDateTime;

use crate::domain::SessionId;
use crate::store::{Store, StoreResult};

pub use crate::store::{ClaimReceiver, ReceiverClaim};

/// The guarded lease: one claim wins, whoever asks.
#[async_trait]
pub trait ReceiverLeases: Send + Sync {
    /// Claims the lease for `c.receiver`. It succeeds when nobody holds an unexpired lease
    /// at `c.now`, when `c.receiver` already holds it, or with `replace`.
    async fn claim(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim>;
    /// Extends the lease to `until`, only for its current holder (a taken-over watcher's
    /// renewal fails, so it can exit quietly).
    async fn renew(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Gives the lease up, only for its current holder (a taken-over watcher's release
    /// clears nothing). A `monitor` wake channel falls back to `none`.
    async fn release(&self, session: SessionId, receiver: &str) -> StoreResult<bool>;
    /// Whether `receiver` holds an unexpired lease for `session` at `now`.
    async fn holds(
        &self,
        session: SessionId,
        receiver: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool>;
    /// Whether any receiver holds an unexpired lease for `session`.
    async fn live(&self, session: SessionId, now: OffsetDateTime) -> StoreResult<bool>;
}

/// The store-backed lease table.
#[derive(Clone)]
pub struct StoreLeases {
    store: Arc<dyn Store>,
}

impl StoreLeases {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl ReceiverLeases for StoreLeases {
    async fn claim(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        self.store.claim_receiver(c).await
    }

    async fn renew(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        self.store.renew_receiver(session, receiver, until).await
    }

    async fn release(&self, session: SessionId, receiver: &str) -> StoreResult<bool> {
        self.store.release_receiver(session, receiver).await
    }

    async fn holds(
        &self,
        session: SessionId,
        receiver: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        Ok(self
            .store
            .receiver_lease(session)
            .await?
            .is_some_and(|lease| lease.receiver == receiver && lease.until > now))
    }

    async fn live(&self, session: SessionId, now: OffsetDateTime) -> StoreResult<bool> {
        Ok(self
            .store
            .receiver_lease(session)
            .await?
            .is_some_and(|lease| lease.until > now))
    }
}
