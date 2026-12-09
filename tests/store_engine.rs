//! The delivery engine's work queue: enqueue dedupes on the PR key and never pulls a
//! backed-off row forward unless nudged, a claim is one guarded statement that leases a due
//! row once, an expired lease is taken over, and finish acts only under the live lease token.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::store::{EngineWork, NewEngineWork, PrKey, Store, WorkEnd, WorkReason, WorkState};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const LEASE: Duration = Duration::minutes(5);

fn key(number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "reyemtech/axle".into(),
        number,
    }
}

async fn enqueue(
    store: &Arc<dyn Store>,
    key: &PrKey,
    reason: WorkReason,
    not_before: OffsetDateTime,
    now: OffsetDateTime,
) -> EngineWork {
    store
        .enqueue_engine_work(&NewEngineWork {
            key,
            reason,
            not_before,
            now,
        })
        .await
        .unwrap()
}

store_matrix!(enqueue_dedupes_on_key, |store: Arc<dyn Store>| async move {
    let k = key(7);
    let first = enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
    let second = enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
    assert_eq!(first.id, second.id);
    assert_eq!(first.state, WorkState::Queued);
    assert_eq!(first.reason, WorkReason::Reconcile);
    assert!(!first.requeue);

    let other = enqueue(&store, &key(8), WorkReason::Reconcile, T0, T0).await;
    assert_ne!(other.id, first.id);

    // One row for the key: claim the two due rows, then nothing is left.
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_some());
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_some());
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_none());
});

store_matrix!(claim_leases_once, |store: Arc<dyn Store>| async move {
    let k = key(7);
    let queued = enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
    let claimed = store
        .claim_engine_work(T0, LEASE)
        .await
        .unwrap()
        .expect("a due row");
    assert_eq!(claimed.id, queued.id);
    assert_eq!(claimed.state, WorkState::Leased);
    assert_eq!(claimed.lease_until, Some(T0 + LEASE));
    assert!(claimed.lease_token.is_some());
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_none());
});

store_matrix!(claim_skips_not_before, |store: Arc<dyn Store>| async move {
    let later = T0 + Duration::minutes(1);
    enqueue(&store, &key(7), WorkReason::Reconcile, later, T0).await;
    assert!(store.claim_engine_work(T0, LEASE).await.unwrap().is_none());
    assert!(
        store
            .claim_engine_work(later, LEASE)
            .await
            .unwrap()
            .is_some()
    );
});

store_matrix!(
    claim_takes_over_expired_lease,
    |store: Arc<dyn Store>| async move {
        enqueue(&store, &key(7), WorkReason::Reconcile, T0, T0).await;
        let first = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let later = T0 + Duration::minutes(6);
        let second = store
            .claim_engine_work(later, LEASE)
            .await
            .unwrap()
            .expect("the lease lapsed");
        assert_eq!(second.id, first.id);
        assert_ne!(second.lease_token, first.lease_token);
        assert!(
            !store
                .finish_engine_work(first.id, first.lease_token.unwrap(), WorkEnd::Done, later)
                .await
                .unwrap()
        );
        assert!(store.engine_work(&key(7)).await.unwrap().is_some());
    }
);

store_matrix!(
    enqueue_reconcile_keeps_backoff,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let backoff = T0 + Duration::minutes(15);
        assert!(
            store
                .finish_engine_work(
                    w.id,
                    w.lease_token.unwrap(),
                    WorkEnd::Retry {
                        not_before: backoff,
                        error_class: "rate_limited",
                        error: "slow down",
                    },
                    T0,
                )
                .await
                .unwrap()
        );

        let soon = T0 + Duration::minutes(1);
        let kept = enqueue(&store, &k, WorkReason::Reconcile, soon, soon).await;
        assert_eq!(kept.not_before, backoff);
        assert_eq!(kept.reason, WorkReason::Reconcile);
        assert_eq!(
            store.engine_work(&k).await.unwrap().unwrap().not_before,
            backoff
        );

        let nudged = enqueue(&store, &k, WorkReason::Nudge, soon, soon).await;
        assert_eq!(nudged.not_before, soon);
        assert_eq!(nudged.reason, WorkReason::Nudge);
        assert_eq!(
            store.engine_work(&k).await.unwrap().unwrap().not_before,
            soon
        );
    }
);

store_matrix!(
    enqueue_while_leased_requeues,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let nudged = enqueue(&store, &k, WorkReason::Nudge, T0, T0).await;
        assert!(nudged.requeue);
        assert_eq!(nudged.state, WorkState::Leased);

        assert!(
            store
                .finish_engine_work(w.id, w.lease_token.unwrap(), WorkEnd::Done, T0)
                .await
                .unwrap()
        );
        let again = store.engine_work(&k).await.unwrap().expect("row stays");
        assert_eq!(again.state, WorkState::Queued);
        assert!(!again.requeue);
        assert_eq!(again.attempts, 0);
        assert!(again.lease_token.is_none());

        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        assert!(
            store
                .finish_engine_work(w.id, w.lease_token.unwrap(), WorkEnd::Done, T0)
                .await
                .unwrap()
        );
        assert!(store.engine_work(&k).await.unwrap().is_none());
    }
);

store_matrix!(
    finish_retry_records_error,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        enqueue(&store, &k, WorkReason::Reconcile, T0, T0).await;
        let w = store.claim_engine_work(T0, LEASE).await.unwrap().unwrap();
        let retry_at = T0 + Duration::minutes(2);
        assert!(
            store
                .finish_engine_work(
                    w.id,
                    w.lease_token.unwrap(),
                    WorkEnd::Retry {
                        not_before: retry_at,
                        error_class: "missing_permission",
                        error: "pull_requests=read",
                    },
                    T0,
                )
                .await
                .unwrap()
        );
        let row = store.engine_work(&k).await.unwrap().unwrap();
        assert_eq!(row.attempts, 1);
        assert_eq!(row.state, WorkState::Queued);
        assert_eq!(row.not_before, retry_at);
        assert_eq!(row.last_error_class.as_deref(), Some("missing_permission"));
        assert_eq!(row.last_error.as_deref(), Some("pull_requests=read"));
        assert!(row.lease_token.is_none() && row.lease_until.is_none());
    }
);
