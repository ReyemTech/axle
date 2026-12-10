//! The delivery engine's work queue: enqueue dedupes on the PR key and never pulls a
//! backed-off row forward unless nudged, a claim is one guarded statement that leases a due
//! row once, an expired lease is taken over, and finish acts only under the live lease token.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::store::{
    ENGINE_PRUNE_BATCH, EnginePruned, EngineWork, NewEngineWork, PrKey, SnapshotWrite, Store,
    StoredSnapshot, WorkEnd, WorkReason, WorkState,
};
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

fn snapshot_json(head: &str) -> serde_json::Value {
    serde_json::json!({ "head": head, "labels": ["a", "b"], "n": 3 })
}

fn write<'a>(
    key: &'a PrKey,
    head: &'a str,
    snapshot: &'a serde_json::Value,
    taken_at: OffsetDateTime,
) -> SnapshotWrite<'a> {
    SnapshotWrite {
        key,
        head_sha: head,
        base_sha: "base0",
        state: "open",
        draft: true,
        ci: "pending",
        merge_state: "behind",
        patch_hash: None,
        snapshot,
        credential: "env:AXL_GITHUB_TOKEN",
        taken_at,
    }
}

store_matrix!(
    upsert_snapshot_round_trips,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        let json = snapshot_json("aaa");
        assert!(
            store
                .upsert_pr_snapshot(&write(&k, "aaa", &json, T0))
                .await
                .unwrap()
        );
        let got = store.pr_snapshot(&k).await.unwrap().expect("stored");
        assert_eq!(
            got,
            StoredSnapshot {
                key: k.clone(),
                head_sha: "aaa".into(),
                base_sha: "base0".into(),
                state: "open".into(),
                draft: true,
                ci: "pending".into(),
                merge_state: "behind".into(),
                patch_hash: None,
                snapshot: json.clone(),
                credential: "env:AXL_GITHUB_TOKEN".into(),
                taken_at: T0,
            }
        );

        // A later write replaces the row, and a patch hash is kept.
        let json2 = snapshot_json("bbb");
        let mut w = write(&k, "bbb", &json2, T0 + Duration::minutes(1));
        w.patch_hash = Some("ph1");
        w.draft = false;
        assert!(store.upsert_pr_snapshot(&w).await.unwrap());
        let got = store.pr_snapshot(&k).await.unwrap().unwrap();
        assert_eq!(got.head_sha, "bbb");
        assert_eq!(got.patch_hash.as_deref(), Some("ph1"));
        assert!(!got.draft);
        assert_eq!(got.snapshot, json2);
        assert!(store.pr_snapshot(&key(8)).await.unwrap().is_none());
    }
);

store_matrix!(
    upsert_snapshot_keeps_newer,
    |store: Arc<dyn Store>| async move {
        let k = key(7);
        let json = snapshot_json("new");
        assert!(
            store
                .upsert_pr_snapshot(&write(&k, "new", &json, T0 + Duration::minutes(2)))
                .await
                .unwrap()
        );
        let older = snapshot_json("old");
        assert!(
            !store
                .upsert_pr_snapshot(&write(&k, "old", &older, T0 + Duration::minutes(1)))
                .await
                .unwrap()
        );
        let got = store.pr_snapshot(&k).await.unwrap().unwrap();
        assert_eq!(got.head_sha, "new");
        assert_eq!(got.taken_at, T0 + Duration::minutes(2));
    }
);

store_matrix!(
    repo_snapshots_by_number,
    |store: Arc<dyn Store>| async move {
        let json = snapshot_json("x");
        let (k7, k3) = (key(7), key(3));
        let other = PrKey {
            repo_path: "reyemtech/other".into(),
            ..key(1)
        };
        for k in [&k7, &k3, &other] {
            store
                .upsert_pr_snapshot(&write(k, "x", &json, T0))
                .await
                .unwrap();
        }
        let got = store
            .repo_pr_snapshots("github", "github.com", "reyemtech/axle")
            .await
            .unwrap();
        let numbers: Vec<i64> = got.iter().map(|s| s.key.number).collect();
        assert_eq!(numbers, vec![3, 7]);
    }
);

store_matrix!(
    prune_engine_log_by_age,
    |store: Arc<dyn Store>| async move {
        let json = snapshot_json("x");
        store
            .upsert_pr_snapshot(&write(&key(1), "x", &json, T0))
            .await
            .unwrap();
        store
            .upsert_pr_snapshot(&write(&key(2), "x", &json, T0 + Duration::days(40)))
            .await
            .unwrap();
        let pruned = store
            .prune_engine_log(T0 + Duration::days(30), ENGINE_PRUNE_BATCH)
            .await
            .unwrap();
        assert_eq!(
            pruned,
            EnginePruned {
                actions: 0,
                snapshots: 1
            }
        );
        assert!(store.pr_snapshot(&key(1)).await.unwrap().is_none());
        assert!(store.pr_snapshot(&key(2)).await.unwrap().is_some());
    }
);

store_matrix!(next_due_is_the_earliest_claimable, |store: Arc<
    dyn Store,
>| async move {
    assert_eq!(
        store.next_engine_work_due().await.unwrap(),
        None,
        "empty queue"
    );
    let later = T0 + Duration::minutes(10);
    let sooner = T0 + Duration::minutes(2);
    enqueue(&store, &key(1), WorkReason::Reconcile, later, T0).await;
    enqueue(&store, &key(2), WorkReason::Reconcile, sooner, T0).await;
    assert_eq!(store.next_engine_work_due().await.unwrap(), Some(sooner));

    // A leased row is claimable again when its lease runs out.
    let claimed = store
        .claim_engine_work(sooner, LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.key, key(2));
    assert_eq!(
        store.next_engine_work_due().await.unwrap(),
        Some(sooner + LEASE)
    );

    // A retry queues it with its backoff: the earliest is that backoff, not the lease.
    let retry_at = sooner + Duration::minutes(1);
    assert!(
        store
            .finish_engine_work(
                claimed.id,
                claimed.lease_token.unwrap(),
                WorkEnd::Retry {
                    not_before: retry_at,
                    error_class: "transient",
                    error: "x",
                },
                sooner,
            )
            .await
            .unwrap()
    );
    assert_eq!(store.next_engine_work_due().await.unwrap(), Some(retry_at));
});
