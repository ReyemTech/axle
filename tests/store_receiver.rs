//! Receiver leases on the store (harness adapters design, "Receiver lease", step 1b): the
//! guarded `claim_receiver` / `renew_receiver` writes, the widened `wake_channel` CHECK, and
//! the `ReceiverLeases` behaviour of `StoreLeases` (ported from step 1a's in-memory tests).

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{SessionId, WakeChannel};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::receiver::{ReceiverLeases, StoreLeases};
use axle::store::{ClaimReceiver, ReceiverClaim, ReceiverLease, Store, StoreError};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-30 12:00 UTC);

/// A registered session.
async fn session(store: &Arc<dyn Store>) -> SessionId {
    let clock = TestClock::new(T0);
    IdentityService::resolve(
        &**store,
        &clock,
        IdentityInput {
            project_key: Some("github.com/reyemtech/axle".into()),
            host: "host".into(),
            harness: "gemini".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap()
    .session
    .id
}

fn claim(session: SessionId, receiver: &str, secs: i64, replace: bool) -> ClaimReceiver {
    claim_at(session, receiver, secs, replace, T0)
}

fn claim_at(
    session: SessionId,
    receiver: &str,
    secs: i64,
    replace: bool,
    now: OffsetDateTime,
) -> ClaimReceiver {
    ClaimReceiver {
        session,
        receiver: receiver.into(),
        until: T0 + Duration::seconds(secs),
        replace,
        now,
    }
}

// ---- the store methods ----

store_matrix!(
    claim_receiver_one_winner,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let store = store.clone();
                tokio::spawn(async move {
                    store
                        .claim_receiver(claim(s, &format!("w{i}"), 30, false))
                        .await
                        .unwrap()
                })
            })
            .collect();
        let mut won = Vec::new();
        for h in handles {
            if let ReceiverClaim::Held { until } = h.await.unwrap() {
                won.push(until);
            }
        }
        assert_eq!(won, vec![T0 + Duration::seconds(30)]);
        let lease = store.receiver_lease(s).await.unwrap().unwrap();
        assert!(lease.receiver.starts_with('w'));
        // Every loser now sees the winner.
        assert_eq!(
            store
                .claim_receiver(claim(s, "late", 30, false))
                .await
                .unwrap(),
            ReceiverClaim::Taken {
                holder: lease.receiver.clone(),
                until: T0 + Duration::seconds(30),
            }
        );
    }
);

store_matrix!(
    renew_receiver_by_holder_only,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        store
            .claim_receiver(claim(s, "a", 30, false))
            .await
            .unwrap();
        let later = T0 + Duration::seconds(60);
        assert!(store.renew_receiver(s, "a", later).await.unwrap());
        assert!(!store.renew_receiver(s, "b", later).await.unwrap());
        assert_eq!(
            store.receiver_lease(s).await.unwrap(),
            Some(ReceiverLease {
                receiver: "a".into(),
                until: later
            })
        );
        // No session, no lease to renew.
        assert!(
            !store
                .renew_receiver(SessionId::new(), "a", later)
                .await
                .unwrap()
        );
        // The holder re-claiming is a renewal.
        assert_eq!(
            store
                .claim_receiver(claim(s, "a", 90, false))
                .await
                .unwrap(),
            ReceiverClaim::Held {
                until: T0 + Duration::seconds(90)
            }
        );
    }
);

store_matrix!(
    receiver_takeover_with_replace,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        store
            .claim_receiver(claim(s, "old", 30, false))
            .await
            .unwrap();
        assert!(matches!(
            store.claim_receiver(claim(s, "new", 30, false)).await.unwrap(),
            ReceiverClaim::Taken { ref holder, .. } if holder == "old"
        ));
        assert!(matches!(
            store
                .claim_receiver(claim(s, "new", 30, true))
                .await
                .unwrap(),
            ReceiverClaim::Held { .. }
        ));
        // The old watcher learns of the takeover on its next renewal.
        assert!(
            !store
                .renew_receiver(s, "old", T0 + Duration::seconds(40))
                .await
                .unwrap()
        );
        assert_eq!(
            store.receiver_lease(s).await.unwrap().unwrap().receiver,
            "new"
        );
    }
);

store_matrix!(
    release_receiver_by_holder_only,
    |store: Arc<dyn Store>| async move {
        let channel = |store: Arc<dyn Store>, s: SessionId| async move {
            store.get_session(s).await.unwrap().unwrap().wake_channel
        };
        let s = session(&store).await;
        store
            .report_turn_at(s, None, Some(WakeChannel::Monitor), None, T0)
            .await
            .unwrap();
        store
            .claim_receiver(claim(s, "old", 30, false))
            .await
            .unwrap();
        store
            .claim_receiver(claim(s, "new", 30, true))
            .await
            .unwrap();
        // A taken-over watcher's (stale) release clears nothing.
        assert!(!store.release_receiver(s, "old").await.unwrap());
        assert_eq!(
            store.receiver_lease(s).await.unwrap().unwrap().receiver,
            "new"
        );
        assert_eq!(channel(store.clone(), s).await, WakeChannel::Monitor);
        // The holder's release clears the lease and the monitor channel with it.
        assert!(store.release_receiver(s, "new").await.unwrap());
        assert_eq!(store.receiver_lease(s).await.unwrap(), None);
        assert_eq!(channel(store.clone(), s).await, WakeChannel::None);
        // Released twice: nothing left to clear.
        assert!(!store.release_receiver(s, "new").await.unwrap());
        // The next watcher claims at once, well before the old lease would have ended.
        assert!(matches!(
            store
                .claim_receiver(claim(s, "next", 30, false))
                .await
                .unwrap(),
            ReceiverClaim::Held { .. }
        ));
        // A channel the bridge found itself survives a release.
        store
            .report_turn_at(s, None, Some(WakeChannel::ClaudeSocket), None, T0)
            .await
            .unwrap();
        assert!(store.release_receiver(s, "next").await.unwrap());
        assert_eq!(channel(store.clone(), s).await, WakeChannel::ClaudeSocket);
        // No session.
        assert!(
            !store
                .release_receiver(SessionId::new(), "next")
                .await
                .unwrap()
        );
    }
);

store_matrix!(receiver_expires, |store: Arc<dyn Store>| async move {
    let s = session(&store).await;
    store
        .claim_receiver(claim(s, "a", 30, false))
        .await
        .unwrap();
    // At the end time exactly the lease has ended.
    let end = T0 + Duration::seconds(30);
    assert_eq!(
        store
            .claim_receiver(claim_at(s, "b", 60, false, end))
            .await
            .unwrap(),
        ReceiverClaim::Held {
            until: T0 + Duration::seconds(60)
        }
    );
    assert!(!store.renew_receiver(s, "a", end).await.unwrap());
    // No session at all.
    assert!(matches!(
        store
            .claim_receiver(claim(SessionId::new(), "a", 30, false))
            .await,
        Err(StoreError::NotFound(_))
    ));
    assert_eq!(store.receiver_lease(SessionId::new()).await.unwrap(), None);
});

// A watcher killed without releasing (tmux kill-server) must not leave its session
// looking wakeable: the sweep clears the lapsed lease and the `monitor` channel with it.
store_matrix!(
    expire_receivers_clears_lapsed_leases_and_monitor,
    |store: Arc<dyn Store>| async move {
        let channel = |store: Arc<dyn Store>, s: SessionId| async move {
            store.get_session(s).await.unwrap().unwrap().wake_channel
        };
        let dead = session(&store).await;
        let live = session(&store).await;
        let socket = session(&store).await;
        for s in [dead, live] {
            store
                .report_turn_at(s, None, Some(WakeChannel::Monitor), None, T0)
                .await
                .unwrap();
        }
        store
            .report_turn_at(socket, None, Some(WakeChannel::ClaudeSocket), None, T0)
            .await
            .unwrap();
        store
            .claim_receiver(claim(dead, "dead", 30, false))
            .await
            .unwrap();
        store
            .claim_receiver(claim(live, "live", 90, false))
            .await
            .unwrap();
        store
            .claim_receiver(claim(socket, "sock", 30, false))
            .await
            .unwrap();

        // Before any lease ends, nothing changes.
        assert!(
            store
                .expire_receivers(T0 + Duration::seconds(29))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(channel(store.clone(), dead).await, WakeChannel::Monitor);

        // At the end time exactly the lease has ended.
        let mut want = vec![dead, socket];
        want.sort_by_key(|s| s.as_uuid());
        assert_eq!(
            store
                .expire_receivers(T0 + Duration::seconds(30))
                .await
                .unwrap(),
            want
        );
        assert_eq!(store.receiver_lease(dead).await.unwrap(), None);
        assert_eq!(channel(store.clone(), dead).await, WakeChannel::None);
        // A channel the bridge found itself survives.
        assert_eq!(store.receiver_lease(socket).await.unwrap(), None);
        assert_eq!(
            channel(store.clone(), socket).await,
            WakeChannel::ClaudeSocket
        );
        // A live lease is untouched.
        assert_eq!(
            store.receiver_lease(live).await.unwrap().unwrap().receiver,
            "live"
        );
        assert_eq!(channel(store.clone(), live).await, WakeChannel::Monitor);
        // Swept once: nothing left to clear.
        assert!(
            store
                .expire_receivers(T0 + Duration::seconds(30))
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(copilot_ui_and_monitor_channels_stored, |store: Arc<
    dyn Store,
>| async move {
    let s = session(&store).await;
    for channel in [
        WakeChannel::CopilotUi,
        WakeChannel::Monitor,
        WakeChannel::Gateway,
    ] {
        store.report_turn(s, None, Some(channel), T0).await.unwrap();
        assert_eq!(
            store.get_session(s).await.unwrap().unwrap().wake_channel,
            channel
        );
    }
});

store_matrix_raw!(
    migration_widens_wake_channel,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let s = session(&store).await;
        for channel in ["copilot-ui", "monitor", "gateway", "codex-app-server"] {
            raw.execute(&format!(
                "UPDATE sessions SET wake_channel = '{channel}' WHERE id = '{s}'"
            ))
            .await;
        }
        assert!(
            raw.try_execute(&format!(
                "UPDATE sessions SET wake_channel = 'bogus' WHERE id = '{s}'"
            ))
            .await
            .is_err(),
            "an unknown channel is refused"
        );
        raw.execute(&format!(
            "UPDATE sessions SET receiver_id = 'w', receiver_until = '2026-11-30T12:00:30.000000Z'
          WHERE id = '{s}'"
        ))
        .await;
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM sessions WHERE id = '{s}' AND receiver_id = 'w'"
            ))
            .await,
            1
        );
        assert_eq!(
            store.receiver_lease(s).await.unwrap(),
            Some(ReceiverLease {
                receiver: "w".into(),
                until: T0 + Duration::seconds(30)
            })
        );
    }
);

// ---- `StoreLeases`: step 1a's lease behaviour, now on the store ----

store_matrix!(store_lease_one_winner, |store: Arc<dyn Store>| async move {
    let leases = Arc::new(StoreLeases::new(store.clone()));
    let s = session(&store).await;
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let leases = leases.clone();
            tokio::spawn(async move {
                leases
                    .claim(claim(s, &format!("w{i}"), 30, false))
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut won = 0;
    for h in handles {
        if matches!(h.await.unwrap(), ReceiverClaim::Held { .. }) {
            won += 1;
        }
    }
    assert_eq!(won, 1);
    assert!(leases.live(s, T0).await.unwrap());
});

store_matrix!(
    store_lease_renew_by_holder_only,
    |store: Arc<dyn Store>| async move {
        let leases = StoreLeases::new(store.clone());
        let s = session(&store).await;
        leases.claim(claim(s, "a", 30, false)).await.unwrap();
        assert!(
            leases
                .renew(s, "a", T0 + Duration::seconds(60))
                .await
                .unwrap()
        );
        assert!(
            !leases
                .renew(s, "b", T0 + Duration::seconds(60))
                .await
                .unwrap()
        );
        assert!(matches!(
            leases.claim(claim(s, "a", 90, false)).await.unwrap(),
            ReceiverClaim::Held { .. }
        ));
    }
);

store_matrix!(store_lease_takeover_with_replace, |store: Arc<
    dyn Store,
>| async move {
    let leases = StoreLeases::new(store.clone());
    let s = session(&store).await;
    leases.claim(claim(s, "old", 30, false)).await.unwrap();
    assert!(matches!(
        leases.claim(claim(s, "new", 30, false)).await.unwrap(),
        ReceiverClaim::Taken { .. }
    ));
    assert!(matches!(
        leases.claim(claim(s, "new", 30, true)).await.unwrap(),
        ReceiverClaim::Held { .. }
    ));
    assert!(
        !leases
            .renew(s, "old", T0 + Duration::seconds(40))
            .await
            .unwrap()
    );
});

store_matrix!(store_lease_expires, |store: Arc<dyn Store>| async move {
    let leases = StoreLeases::new(store.clone());
    let s = session(&store).await;
    assert!(!leases.live(s, T0).await.unwrap());
    leases.claim(claim(s, "a", 30, false)).await.unwrap();
    let later = T0 + Duration::seconds(31);
    assert!(!leases.live(s, later).await.unwrap());
    assert!(matches!(
        leases
            .claim(claim_at(s, "b", 60, false, later))
            .await
            .unwrap(),
        ReceiverClaim::Held { .. }
    ));
});

// Replaces step 1a's `memory_lease_empty_after_restart`: the lease is on the session row
// now, so a new `StoreLeases` (a restarted server) still sees it.
store_matrix!(
    store_lease_survives_restart,
    |store: Arc<dyn Store>| async move {
        let s = session(&store).await;
        StoreLeases::new(store.clone())
            .claim(claim(s, "a", 30, false))
            .await
            .unwrap();
        let restarted = StoreLeases::new(store.clone());
        assert!(restarted.live(s, T0).await.unwrap());
        assert!(matches!(
            restarted.claim(claim(s, "b", 30, false)).await.unwrap(),
            ReceiverClaim::Taken { .. }
        ));
    }
);
