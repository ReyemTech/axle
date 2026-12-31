//! The engine's send ledger: a send is claimed once, a failed one waits for its backoff and
//! is given up after the cap, a claim whose lease ran out (a crash between the action and its
//! record) is taken over with the earlier claim time, a seeded send blocks every claim, and
//! only the attempt holding the claim may finish it.

use crate::common;

use std::sync::Arc;

use axle::store::{
    EngineSendClaim, EngineSendFinish, EngineSendSeed, PrKey, SendClaim, SendState, Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const LEASE: Duration = Duration::minutes(2);

fn key() -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 7,
    }
}

fn claim<'a>(k: &'a PrKey, send_key: &'a str, now: OffsetDateTime) -> EngineSendClaim<'a> {
    EngineSendClaim {
        key: k,
        head_sha: "aaa",
        rule: "ci_note",
        action_kind: "note_ci_failing",
        task_id: None,
        send_key,
        lease: LEASE,
        max_attempts: 3,
        now,
    }
}

async fn finish(
    store: &Arc<dyn Store>,
    send_key: &str,
    attempt: i64,
    state: SendState,
    next: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> bool {
    let Some(lease_token) = store
        .engine_send(send_key)
        .await
        .unwrap()
        .and_then(|row| row.lease_token)
    else {
        return false;
    };
    store
        .finish_engine_send(&EngineSendFinish {
            send_key,
            attempt,
            lease_token,
            state,
            error_class: (state == SendState::Failed).then_some("unreachable"),
            reason: "r",
            next_attempt_at: next,
            refund: false,
            now,
        })
        .await
        .unwrap()
}

store_matrix!(send_claims_once, |store: Arc<dyn Store>| async move {
    let k = key();
    let c = store
        .claim_engine_send(&claim(&k, "t/a", T0))
        .await
        .unwrap();
    assert!(matches!(
        c,
        SendClaim::Claimed {
            attempt: 1,
            resumed_from: None,
            ..
        }
    ));
    assert!(matches!(
        store
            .claim_engine_send(&claim(&k, "t/a", T0))
            .await
            .unwrap(),
        SendClaim::Busy(_)
    ));
    assert!(finish(&store, "t/a", 1, SendState::Sent, None, T0).await);
    let SendClaim::Finished(row) = store
        .claim_engine_send(&claim(&k, "t/a", T0 + Duration::hours(1)))
        .await
        .unwrap()
    else {
        panic!("a sent key is finished");
    };
    assert_eq!(row.state, SendState::Sent);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.finished_at, Some(T0));
    assert!(!row.backfilled);
    assert_eq!(row.key, k);
    // Another key is its own claim.
    assert!(matches!(
        store
            .claim_engine_send(&claim(&k, "t/b", T0))
            .await
            .unwrap(),
        SendClaim::Claimed { attempt: 1, .. }
    ));
});

store_matrix!(
    send_backoff_and_give_up,
    |store: Arc<dyn Store>| async move {
        let k = key();
        store
            .claim_engine_send(&claim(&k, "t/a", T0))
            .await
            .unwrap();
        let retry = T0 + Duration::minutes(1);
        assert!(finish(&store, "t/a", 1, SendState::Failed, Some(retry), T0).await);
        let SendClaim::Waiting(row) = store
            .claim_engine_send(&claim(&k, "t/a", T0))
            .await
            .unwrap()
        else {
            panic!("not due yet");
        };
        assert_eq!(row.error_class.as_deref(), Some("unreachable"));
        assert_eq!(row.next_attempt_at, Some(retry));
        assert!(matches!(
            store
                .claim_engine_send(&claim(&k, "t/a", retry))
                .await
                .unwrap(),
            SendClaim::Claimed {
                attempt: 2,
                resumed_from: None,
                ..
            }
        ));
        assert!(finish(&store, "t/a", 2, SendState::Failed, Some(retry), retry).await);
        assert!(matches!(
            store
                .claim_engine_send(&claim(&k, "t/a", retry))
                .await
                .unwrap(),
            SendClaim::Claimed { attempt: 3, .. }
        ));
        assert!(finish(&store, "t/a", 3, SendState::Failed, Some(retry), retry).await);
        assert!(matches!(
            store
                .claim_engine_send(&claim(&k, "t/a", retry + Duration::hours(1)))
                .await
                .unwrap(),
            SendClaim::GaveUp(r) if r.attempts == 3
        ));
    }
);

store_matrix!(
    send_dead_letter_can_be_retried_from_shared_queue,
    |store: Arc<dyn Store>| async move {
        let k = key();
        for attempt in 1..=3 {
            assert!(matches!(
                store.claim_engine_send(&claim(&k, "t/dead", T0)).await.unwrap(),
                SendClaim::Claimed { attempt: got, .. } if got == attempt
            ));
            assert!(finish(&store, "t/dead", attempt, SendState::Failed, Some(T0), T0).await);
        }
        let stuck = store
            .list_stuck_effects(axle::store::StuckEffectsQuery { now: T0, limit: 10 })
            .await
            .unwrap();
        let effect = stuck
            .into_iter()
            .find(|effect| effect.kind == "engine_send" && effect.effect_key == "t/dead")
            .expect("exhausted send is visible in the shared dead-letter queue");
        assert_eq!(effect.state, "dead");
        assert!(store.retry_dead_effect(effect.id, T0).await.unwrap());
        assert!(matches!(
            store
                .claim_engine_send(&claim(&k, "t/dead", T0))
                .await
                .unwrap(),
            SendClaim::Claimed { attempt: 1, .. }
        ));
    }
);

store_matrix!(
    manual_idempotency_send_is_not_operator_retried,
    |store: Arc<dyn Store>| async move {
        // The production shape (`service::engine_api`): rule `manual@<digest>`, key
        // `manual:<Idempotency-Key>`.
        let k = key();
        let request = EngineSendClaim {
            key: &k,
            head_sha: "aaa",
            rule: "manual@digest",
            action_kind: "custom_manual_action",
            task_id: None,
            send_key: "manual:k1",
            lease: LEASE,
            max_attempts: 1,
            now: T0,
        };
        assert!(matches!(
            store.claim_engine_send(&request).await.unwrap(),
            SendClaim::Claimed { attempt: 1, .. }
        ));
        assert!(finish(&store, "manual:k1", 1, SendState::Failed, Some(T0), T0).await);
        let effect = store
            .list_stuck_effects(axle::store::StuckEffectsQuery { now: T0, limit: 10 })
            .await
            .unwrap()
            .into_iter()
            .find(|effect| effect.kind == "engine_send" && effect.effect_key == "manual:k1")
            .expect("failed one-shot send is dead-lettered");
        assert!(!store.retry_dead_effect(effect.id, T0).await.unwrap());
        assert!(matches!(
            store.claim_engine_send(&request).await.unwrap(),
            SendClaim::GaveUp(_)
        ));
    }
);

store_matrix!(
    send_stale_lease_is_reclaimed_with_previous_claim,
    |store: Arc<dyn Store>| async move {
        let k = key();
        store
            .claim_engine_send(&claim(&k, "t/a", T0))
            .await
            .unwrap();
        // The process died before finishing: once the lease runs out the next attempt takes
        // it over and learns when the lost attempt started.
        let later = T0 + LEASE + Duration::seconds(1);
        let resumed_from = match store
            .claim_engine_send(&claim(&k, "t/a", later))
            .await
            .unwrap()
        {
            SendClaim::Claimed {
                attempt: 2,
                resumed_from,
                ..
            } => resumed_from,
            other => panic!("expected second claimed attempt, got {other:?}"),
        };
        assert_eq!(resumed_from, Some(T0));
        // The lost attempt can no longer finish it.
        assert!(!finish(&store, "t/a", 1, SendState::Sent, None, later).await);
        assert!(finish(&store, "t/a", 2, SendState::Sent, None, later).await);
    }
);

store_matrix!(send_seed_is_idempotent_and_blocks_claim, |store: Arc<
    dyn Store,
>| async move {
    let k = key();
    let seed = EngineSendSeed {
        key: &k,
        head_sha: "aaa",
        rule: "ci_note",
        action_kind: "note_ci_failing",
        task_id: Some(uuid::Uuid::nil()),
        send_key: "t/a",
        reason: "the old poller noted it",
        now: T0,
    };
    assert!(store.seed_engine_send(&seed).await.unwrap());
    assert!(!store.seed_engine_send(&seed).await.unwrap());
    let SendClaim::Finished(row) = store
        .claim_engine_send(&claim(&k, "t/a", T0))
        .await
        .unwrap()
    else {
        panic!("a seeded key is finished");
    };
    assert!(row.backfilled);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.reason, "the old poller noted it");
    assert_eq!(row.task_id, Some(uuid::Uuid::nil()));
    // A seed never overwrites a send in progress.
    store
        .claim_engine_send(&claim(&k, "t/b", T0))
        .await
        .unwrap();
    assert!(
        !store
            .seed_engine_send(&EngineSendSeed {
                send_key: "t/b",
                ..seed
            })
            .await
            .unwrap()
    );
    assert_eq!(
        store.engine_send("t/b").await.unwrap().unwrap().state,
        SendState::Sending
    );
    assert!(store.engine_send("t/none").await.unwrap().is_none());
});

store_matrix!(send_finish_is_guarded_by_attempt, |store: Arc<
    dyn Store,
>| async move {
    let k = key();
    store
        .claim_engine_send(&claim(&k, "t/a", T0))
        .await
        .unwrap();
    assert!(!finish(&store, "t/a", 2, SendState::Sent, None, T0).await);
    assert!(finish(&store, "t/a", 1, SendState::Skipped, None, T0).await);
    assert!(
        !finish(&store, "t/a", 1, SendState::Sent, None, T0).await,
        "only once"
    );
    assert_eq!(
        store.engine_send("t/a").await.unwrap().unwrap().state,
        SendState::Skipped
    );
});

/// The same send key in two scopes is two independent sends.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn send_keys_are_per_scope() {
    use axle::store::{DEFAULT_SCOPE_NAME, open_storage};
    let schema = common::pg_bare_schema().await;
    let backend = schema.backend_as(common::APP_ROLE);
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        common::ensure_role(&admin, common::APP_ROLE).await;
        let storage = open_storage(&backend).await.unwrap();
        let b = storage.create_scope("b", T0).await.unwrap();
        let a = storage
            .scope_by_name(DEFAULT_SCOPE_NAME)
            .await
            .unwrap()
            .unwrap();
        let in_a = storage.scope(a.id).await.unwrap().unwrap();
        let in_b = storage.scope(b.id).await.unwrap().unwrap();
        let k = key();
        assert!(matches!(
            in_a.claim_engine_send(&claim(&k, "t/a", T0)).await.unwrap(),
            SendClaim::Claimed { attempt: 1, .. }
        ));
        assert!(matches!(
            in_b.claim_engine_send(&claim(&k, "t/a", T0)).await.unwrap(),
            SendClaim::Claimed { attempt: 1, .. }
        ));
        assert!(in_a.engine_send("t/a").await.unwrap().is_some());
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

store_matrix!(send_concurrent_claims_have_one_winner, |store: Arc<
    dyn Store,
>| async move {
    let k = key();
    let claims = (0..8).map(|_| {
        let store = store.clone();
        let k = k.clone();
        tokio::spawn(async move {
            store
                .claim_engine_send(&claim(&k, "t/race", T0))
                .await
                .unwrap()
        })
    });
    let mut won = 0;
    for c in claims {
        match c.await.unwrap() {
            SendClaim::Claimed { .. } => won += 1,
            SendClaim::Busy(_) => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(won, 1, "exactly one claim wins");
});

store_matrix!(send_deferred_attempt_is_refunded, |store: Arc<
    dyn Store,
>| async move {
    let k = key();
    for _ in 0..5 {
        let SendClaim::Claimed {
            attempt,
            lease_token,
            ..
        } = store
            .claim_engine_send(&claim(&k, "t/a", T0))
            .await
            .unwrap()
        else {
            panic!("claimable");
        };
        assert_eq!(attempt, 1, "a deferred attempt does not count");
        assert!(
            store
                .finish_engine_send(&EngineSendFinish {
                    send_key: "t/a",
                    attempt,
                    lease_token,
                    state: SendState::Failed,
                    error_class: Some("deferred"),
                    reason: "row behind",
                    next_attempt_at: Some(T0),
                    refund: true,
                    now: T0,
                })
                .await
                .unwrap()
        );
    }
});

// A refund returns the counter to its value before the refunded claim, so every later claim
// numbers above an attempt whose lease ran out: that stale attempt can never finish the send.
store_matrix!(send_refund_keeps_a_stale_attempt_out, |store: Arc<
    dyn Store,
>| async move {
    let k = key();
    let claimed = |now| {
        let store = store.clone();
        let k = k.clone();
        async move {
            match store
                .claim_engine_send(&claim(&k, "t/s", now))
                .await
                .unwrap()
            {
                SendClaim::Claimed {
                    attempt,
                    lease_token,
                    ..
                } => (attempt, lease_token),
                other => panic!("claimable: {other:?}"),
            }
        }
    };
    let (stale, stale_token) = claimed(T0).await;
    let later = T0 + LEASE + Duration::seconds(1);
    let (taken, taken_token) = claimed(later).await;
    assert!(taken > stale);
    assert!(
        store
            .finish_engine_send(&EngineSendFinish {
                send_key: "t/s",
                attempt: taken,
                lease_token: taken_token,
                state: SendState::Failed,
                error_class: Some("deferred"),
                reason: "row behind",
                next_attempt_at: Some(later),
                refund: true,
                now: later,
            })
            .await
            .unwrap()
    );
    let (next, _) = claimed(later).await;
    assert!(next > stale, "{next} reuses the stale attempt's {stale}");
    assert!(
        !store
            .finish_engine_send(&EngineSendFinish {
                send_key: "t/s",
                attempt: stale,
                lease_token: stale_token,
                state: SendState::Sent,
                error_class: None,
                reason: "stale attempt",
                next_attempt_at: None,
                refund: false,
                now: later,
            })
            .await
            .unwrap()
    );
    assert!(finish(&store, "t/s", next, SendState::Sent, None, later).await);
});

store_matrix!(legacy_admission_claim, |store: Arc<dyn Store>| async move {
    let k = key();
    let refused = "failed for good: GitHub did not add the pull request to its merge queue. Nothing was merged; open the PR on GitHub to see what its merge queue needs.";
    let pending = "gave up after 3 queue attempts: GitHub is still processing the pull request's merge queue request. Nothing was merged; open the PR on GitHub to see what its merge queue needs.";
    let required = "failed for good: GitHub says the base branch requires its merge queue. Nothing was merged; open the PR on GitHub to see what its merge queue needs.";
    for (suffix, rule, class, reason, state, recover) in [
        (
            ":owner:r1",
            "auto_merge",
            "queue_refused",
            refused,
            SendState::Skipped,
            false,
        ),
        (
            "manual",
            "manual",
            "queue_refused",
            refused,
            SendState::Skipped,
            false,
        ),
        (
            "required",
            "auto_merge",
            "queue_refused",
            required,
            SendState::Skipped,
            false,
        ),
        (
            "sent",
            "auto_merge",
            "queue_refused",
            refused,
            SendState::Sent,
            false,
        ),
        (
            "wrong",
            "auto_merge",
            "queue_pending",
            refused,
            SendState::Skipped,
            false,
        ),
        (
            "",
            "auto_merge",
            "queue_refused",
            refused,
            SendState::Skipped,
            true,
        ),
        (
            "pending",
            "auto_merge",
            "queue_pending",
            pending,
            SendState::Skipped,
            true,
        ),
    ] {
        let send_key = format!("auto_merge:github.com/acme/web#7@aaa{suffix}");
        let c = EngineSendClaim {
            rule,
            action_kind: "merge_pr",
            task_id: Some(uuid::Uuid::now_v7()),
            max_attempts: i64::MAX,
            ..claim(&k, &send_key, T0)
        };
        let SendClaim::Claimed {
            attempt,
            lease_token,
            ..
        } = store.claim_engine_send(&c).await.unwrap()
        else {
            panic!()
        };
        assert!(
            store
                .finish_engine_send(&EngineSendFinish {
                    send_key: &send_key,
                    attempt,
                    lease_token,
                    state,
                    error_class: Some(class),
                    reason,
                    next_attempt_at: None,
                    refund: false,
                    now: T0
                })
                .await
                .unwrap()
        );
        for mismatch in [
            EngineSendClaim {
                head_sha: "bbb",
                ..c.clone()
            },
            EngineSendClaim {
                task_id: None,
                ..c.clone()
            },
        ] {
            assert!(matches!(
                store.claim_engine_send(&mismatch).await.unwrap(),
                SendClaim::Finished(_)
            ));
        }
        let (a, b) = tokio::join!(store.claim_engine_send(&c), store.claim_engine_send(&c));
        let outcomes = [a.unwrap(), b.unwrap()];
        if recover {
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|r| matches!(r, SendClaim::Claimed { attempt: 2, .. }))
                    .count(),
                1,
                "{outcomes:?}"
            );
            assert!(outcomes.iter().any(|r| matches!(r, SendClaim::Busy(_))));
        } else {
            assert!(
                outcomes.iter().all(|r| matches!(r, SendClaim::Finished(_))),
                "{outcomes:?}"
            );
        }
    }
});

// The legacy `engine_sends` lease columns are a mirror older pods write: a claim and its
// finish follow the effects queue whatever they hold.
store_matrix_raw!(
    send_legacy_columns_are_not_fences,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let k = key();
        let SendClaim::Claimed {
            attempt,
            lease_token,
            ..
        } = store
            .claim_engine_send(&claim(&k, "t/legacy", T0))
            .await
            .unwrap()
        else {
            panic!("a new key is claimed");
        };
        let stale = uuid::Uuid::now_v7();
        // The mirror says another token holds a lapsed lease and the next try is far off.
        raw.execute(&format!(
            "UPDATE engine_sends SET lease_token = '{stale}', lease_until = '2000-01-01T00:00:00Z', \
             next_attempt_at = '2099-01-01T00:00:00Z' WHERE send_key = 't/legacy'"
        ))
        .await;
        let row = store.engine_send("t/legacy").await.unwrap().unwrap();
        assert_eq!(row.lease_token, Some(lease_token), "read from the queue");
        assert_eq!(row.lease_until, Some(T0 + LEASE));
        assert_eq!(row.next_attempt_at, None);
        assert!(matches!(
            store
                .claim_engine_send(&claim(&k, "t/legacy", T0 + Duration::seconds(30)))
                .await
                .unwrap(),
            SendClaim::Busy(_)
        ));
        let done = |lease_token| EngineSendFinish {
            send_key: "t/legacy",
            attempt,
            lease_token,
            state: SendState::Sent,
            error_class: None,
            reason: "r",
            next_attempt_at: None,
            refund: false,
            now: T0 + Duration::seconds(30),
        };
        assert!(!store.finish_engine_send(&done(stale)).await.unwrap());
        assert!(store.finish_engine_send(&done(lease_token)).await.unwrap());
        assert!(
            !store.finish_engine_send(&done(lease_token)).await.unwrap(),
            "it settles once"
        );
        assert!(matches!(
            store
                .claim_engine_send(&claim(&k, "t/legacy", T0 + Duration::hours(1)))
                .await
                .unwrap(),
            SendClaim::Finished(r) if r.state == SendState::Sent
        ));
    }
);
