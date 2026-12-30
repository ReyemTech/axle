//! Forge webhook bookkeeping in the store: a delivery id is taken once per scope, and each
//! delivery is counted in its (forge, host, source, UTC day) bucket.

use std::sync::Arc;

use axle::store::{
    QueuedWebhook, Store, WEBHOOK_LEASE, WebhookEnqueue, WebhookHealthRow, WebhookOutcome,
    WebhookRecord, WebhookSettle, webhook_day,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

async fn record(
    store: &Arc<dyn Store>,
    source: &str,
    outcome: WebhookOutcome,
    now: OffsetDateTime,
) {
    store
        .record_webhook(&WebhookRecord {
            forge: "github",
            host: "github.com",
            source,
            event: Some("pull_request"),
            outcome,
            now,
        })
        .await
        .expect("record");
}

store_matrix!(claim_delivery_once, |store: Arc<dyn Store>| async move {
    assert!(
        store
            .claim_webhook_delivery("github", "github.com", "abc", T0)
            .await
            .unwrap()
    );
    assert!(
        !store
            .claim_webhook_delivery("github", "github.com", "abc", T0)
            .await
            .unwrap()
    );
    assert!(
        store
            .claim_webhook_delivery("github", "ghe.example.com", "abc", T0)
            .await
            .unwrap()
    );
});

store_matrix!(
    record_counts_by_outcome,
    |store: Arc<dyn Store>| async move {
        record(&store, "42", WebhookOutcome::Accepted, T0).await;
        record(
            &store,
            "42",
            WebhookOutcome::Accepted,
            T0 + Duration::minutes(1),
        )
        .await;
        record(
            &store,
            "42",
            WebhookOutcome::BadSignature,
            T0 + Duration::minutes(2),
        )
        .await;
        record(
            &store,
            "42",
            WebhookOutcome::Unbound,
            T0 + Duration::minutes(3),
        )
        .await;
        let rows = store
            .webhook_health("github", webhook_day(T0))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let r = &rows[0];
        assert_eq!((r.accepted, r.bad_signature, r.unbound), (2, 1, 1));
        assert_eq!((r.ignored, r.duplicate, r.parse), (0, 0, 0));
        assert_eq!(r.source, "42");
        assert_eq!(r.day, webhook_day(T0));
        assert_eq!(r.last_event.as_deref(), Some("pull_request"));
        // Unbound is verified, so it is the last ok.
        assert_eq!(r.last_ok_at, Some(T0 + Duration::minutes(3)));
        assert_eq!(r.last_failure_at, Some(T0 + Duration::minutes(2)));
        assert_eq!(r.last_failure_reason.as_deref(), Some("bad_signature"));
        assert_eq!(r.updated_at, T0 + Duration::minutes(3));
    }
);

// The buffered counts of several deliveries, written at once, are the buckets one write per
// delivery would have left.
store_matrix!(
    buffered_counts_match_one_write_per_delivery,
    |store: Arc<dyn Store>| async move {
        let buffer = axle::service::forge_webhooks::WebhookHealthBuffer::default();
        let deliveries = [
            ("42", WebhookOutcome::Accepted, 0),
            ("42", WebhookOutcome::BadSignature, 1),
            ("42", WebhookOutcome::Duplicate, 2),
            ("", WebhookOutcome::Parse, 3),
            ("42", WebhookOutcome::Ignored, 4),
        ];
        for (source, outcome, minute) in deliveries {
            buffer.record(&WebhookRecord {
                forge: "github",
                host: "github.com",
                source,
                event: Some("push"),
                outcome,
                now: T0 + Duration::minutes(minute),
            });
        }
        // A bucket already holding counts is added to.
        record(
            &store,
            "42",
            WebhookOutcome::Accepted,
            T0 - Duration::minutes(1),
        )
        .await;
        buffer.flush(&*store).await.unwrap();
        buffer.flush(&*store).await.unwrap();
        let rows = store
            .webhook_health("github", webhook_day(T0))
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        let (failed, ok) = (&rows[0], &rows[1]);
        assert_eq!((failed.source.as_str(), failed.parse), ("", 1));
        assert_eq!(failed.last_failure_reason.as_deref(), Some("parse"));
        assert_eq!(failed.last_event, None);
        assert_eq!(
            (
                ok.accepted,
                ok.bad_signature,
                ok.duplicate,
                ok.ignored,
                ok.parse
            ),
            (2, 1, 1, 1, 0)
        );
        assert_eq!(ok.last_event.as_deref(), Some("push"));
        assert_eq!(ok.last_ok_at, Some(T0 + Duration::minutes(4)));
        assert_eq!(ok.last_failure_at, Some(T0 + Duration::minutes(1)));
        assert_eq!(ok.last_failure_reason.as_deref(), Some("bad_signature"));
        assert_eq!(ok.updated_at, T0 + Duration::minutes(4));
    }
);

// Two replicas' batches for one bucket can land newest first: the counters still add, and
// the later last-* times, with the event and reason paired with them, are kept.
store_matrix!(
    an_older_batch_landing_last_keeps_the_newest_times,
    |store: Arc<dyn Store>| async move {
        let batch = |deliveries: &[(WebhookOutcome, &'static str, i64)]| {
            let mut rows: Option<WebhookHealthRow> = None;
            for (outcome, event, minute) in deliveries {
                let row = WebhookHealthRow::of(&WebhookRecord {
                    forge: "github",
                    host: "github.com",
                    source: "42",
                    event: Some(event),
                    outcome: *outcome,
                    now: T0 + Duration::minutes(*minute),
                });
                match &mut rows {
                    Some(r) => r.absorb(row),
                    None => rows = Some(row),
                }
            }
            rows.unwrap()
        };
        // Folded out of order inside one batch too: the later times still win.
        let newer = batch(&[
            (WebhookOutcome::Accepted, "push", 10),
            (WebhookOutcome::BadSignature, "push", 9),
            (WebhookOutcome::Parse, "late", 3),
            (WebhookOutcome::Ignored, "late", 4),
        ]);
        let older = batch(&[
            (WebhookOutcome::Accepted, "ping", 1),
            (WebhookOutcome::Parse, "ping", 2),
        ]);
        store.add_webhook_health(&[newer]).await.unwrap();
        store.add_webhook_health(&[older]).await.unwrap();
        let rows = store
            .webhook_health("github", webhook_day(T0))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let r = &rows[0];
        assert_eq!(
            (r.accepted, r.ignored, r.bad_signature, r.parse),
            (2, 1, 1, 2)
        );
        assert_eq!(r.last_ok_at, Some(T0 + Duration::minutes(10)));
        assert_eq!(r.last_event.as_deref(), Some("push"));
        assert_eq!(r.last_failure_at, Some(T0 + Duration::minutes(9)));
        assert_eq!(r.last_failure_reason.as_deref(), Some("bad_signature"));
        assert_eq!(r.updated_at, T0 + Duration::minutes(10));
    }
);

store_matrix!(
    record_buckets_by_day_and_source,
    |store: Arc<dyn Store>| async move {
        record(&store, "42", WebhookOutcome::Accepted, T0).await;
        record(
            &store,
            "42",
            WebhookOutcome::Ignored,
            T0 + Duration::days(1),
        )
        .await;
        record(&store, "", WebhookOutcome::BadSignature, T0).await;
        let rows = store
            .webhook_health("github", webhook_day(T0))
            .await
            .unwrap();
        let keys: Vec<(String, i64, i64, i64)> = rows
            .iter()
            .map(|r| (r.source.clone(), r.accepted, r.ignored, r.bad_signature))
            .collect();
        assert_eq!(
            keys,
            vec![
                (String::new(), 0, 0, 1),
                ("42".to_string(), 1, 0, 0),
                ("42".to_string(), 0, 1, 0),
            ]
        );
        // A failure sets no event or ok time.
        assert_eq!(rows[0].last_event, None);
        assert_eq!(rows[0].last_ok_at, None);
    }
);

store_matrix!(
    health_since_filters_days,
    |store: Arc<dyn Store>| async move {
        record(&store, "42", WebhookOutcome::Accepted, T0).await;
        record(
            &store,
            "42",
            WebhookOutcome::Accepted,
            T0 + Duration::days(2),
        )
        .await;
        let rows = store
            .webhook_health("github", webhook_day(T0 + Duration::days(1)))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].day, webhook_day(T0 + Duration::days(2)));
        assert!(
            store
                .webhook_health("gitlab", webhook_day(T0))
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    prune_webhook_log_by_age,
    |store: Arc<dyn Store>| async move {
        store
            .claim_webhook_delivery("github", "github.com", "old", T0)
            .await
            .unwrap();
        store
            .claim_webhook_delivery("github", "github.com", "new", T0 + Duration::days(3))
            .await
            .unwrap();
        record(&store, "42", WebhookOutcome::Accepted, T0).await;
        record(
            &store,
            "42",
            WebhookOutcome::Accepted,
            T0 + Duration::days(3),
        )
        .await;
        let gone = store
            .prune_webhook_log(T0 + Duration::days(2), 100)
            .await
            .unwrap();
        assert_eq!(gone, 2);
        // The old id is free again; the new one is still held.
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "old", T0)
                .await
                .unwrap()
        );
        assert!(
            !store
                .claim_webhook_delivery("github", "github.com", "new", T0)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .webhook_health("github", webhook_day(T0))
                .await
                .unwrap()
                .len(),
            1
        );
        // Batches are honoured.
        for i in 0..3 {
            store
                .claim_webhook_delivery("github", "github.com", &format!("b{i}"), T0)
                .await
                .unwrap();
        }
        assert_eq!(
            store
                .prune_webhook_log(T0 + Duration::days(1), 2)
                .await
                .unwrap(),
            2
        );
    }
);

store_matrix!(
    crashed_claim_is_taken_over_after_the_window,
    |store: Arc<dyn Store>| async move {
        // Claimed, then the worker died before finishing.
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "c", T0)
                .await
                .unwrap()
        );
        // A redelivery inside the window is a duplicate…
        assert!(
            !store
                .claim_webhook_delivery("github", "github.com", "c", T0 + Duration::seconds(119))
                .await
                .unwrap()
        );
        // …after it, it is claimed again and can be processed.
        let later = T0 + Duration::minutes(2) + Duration::seconds(1);
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "c", later)
                .await
                .unwrap()
        );
        // That claim is fresh again.
        assert!(
            !store
                .claim_webhook_delivery("github", "github.com", "c", later + Duration::seconds(5))
                .await
                .unwrap()
        );
    }
);

store_matrix!(
    done_delivery_is_a_duplicate,
    |store: Arc<dyn Store>| async move {
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "d", T0)
                .await
                .unwrap()
        );
        store
            .finish_webhook_delivery("github", "github.com", "d", T0 + Duration::seconds(1))
            .await
            .unwrap();
        // Done is final, however late the redelivery.
        assert!(
            !store
                .claim_webhook_delivery("github", "github.com", "d", T0 + Duration::days(1))
                .await
                .unwrap()
        );
    }
);

store_matrix!(
    processing_delivery_within_window_is_a_duplicate,
    |store: Arc<dyn Store>| async move {
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "p", T0)
                .await
                .unwrap()
        );
        assert!(
            !store
                .claim_webhook_delivery("github", "github.com", "p", T0 + Duration::seconds(30))
                .await
                .unwrap()
        );
        // Finishing an unknown id changes nothing and does not fail.
        store
            .finish_webhook_delivery("github", "github.com", "nope", T0)
            .await
            .unwrap();
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "nope", T0)
                .await
                .unwrap()
        );
    }
);

fn enqueue<'a>(id: &'a str, body: &'a [u8], now: OffsetDateTime) -> WebhookEnqueue<'a> {
    WebhookEnqueue {
        forge: "github",
        host: "github.com",
        delivery_id: id,
        event: "pull_request",
        body,
        hook_project: None,
        now,
    }
}

async fn settle(
    store: &Arc<dyn Store>,
    item: &QueuedWebhook,
    attempts: i64,
    how: WebhookSettle,
    now: OffsetDateTime,
) -> bool {
    store
        .settle_webhook_delivery(
            &item.forge,
            &item.host,
            &item.delivery_id,
            attempts,
            &how,
            now,
        )
        .await
        .unwrap()
}

store_matrix!(
    enqueue_is_a_duplicate_while_queued_and_after_done,
    |store: Arc<dyn Store>| async move {
        let project = axle::domain::ProjectId::new();
        let mut w = enqueue("d1", b"{\"a\":1}", T0);
        w.hook_project = Some(project);
        assert!(store.enqueue_webhook_delivery(&w).await.unwrap());
        // Queued, even past the legacy claim window: a duplicate.
        let later = enqueue("d1", b"{}", T0 + Duration::minutes(10));
        assert!(!store.enqueue_webhook_delivery(&later).await.unwrap());
        // The legacy claim does not take a queued row either.
        assert!(
            !store
                .claim_webhook_delivery("github", "github.com", "d1", T0 + Duration::minutes(10))
                .await
                .unwrap()
        );
        let items = store.claim_webhook_deliveries(T0, 10).await.unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.body, b"{\"a\":1}".to_vec(), "the first body kept");
        assert_eq!(item.event, "pull_request");
        assert_eq!(item.hook_project, Some(project));
        assert_eq!(item.attempts, 1);
        assert_eq!(item.received_at, T0);
        assert!(settle(&store, item, 1, WebhookSettle::Done, T0).await);
        assert!(!store.enqueue_webhook_delivery(&later).await.unwrap());
        assert!(
            store
                .claim_webhook_deliveries(T0 + Duration::days(1), 10)
                .await
                .unwrap()
                .is_empty(),
            "done drops the body: never claimed again"
        );
    }
);

store_matrix!(
    enqueue_takes_over_only_a_stale_legacy_claim,
    |store: Arc<dyn Store>| async move {
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "d1", T0)
                .await
                .unwrap()
        );
        let fresh = enqueue("d1", b"{}", T0 + Duration::minutes(1));
        assert!(!store.enqueue_webhook_delivery(&fresh).await.unwrap());
        let stale = enqueue("d1", b"{}", T0 + Duration::minutes(3));
        assert!(store.enqueue_webhook_delivery(&stale).await.unwrap());
        let items = store
            .claim_webhook_deliveries(T0 + Duration::minutes(3), 10)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].attempts, 1);
        // A finished legacy claim is never taken over.
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "d2", T0)
                .await
                .unwrap()
        );
        store
            .finish_webhook_delivery("github", "github.com", "d2", T0)
            .await
            .unwrap();
        let d2 = enqueue("d2", b"{}", T0 + Duration::hours(1));
        assert!(!store.enqueue_webhook_delivery(&d2).await.unwrap());
    }
);

store_matrix!(
    claim_takes_the_oldest_first,
    |store: Arc<dyn Store>| async move {
        for (id, at) in [("c", 2), ("a", 0), ("b", 1)] {
            let w = enqueue(id, b"{}", T0 + Duration::seconds(at));
            assert!(store.enqueue_webhook_delivery(&w).await.unwrap());
        }
        let now = T0 + Duration::minutes(1);
        let first = store.claim_webhook_deliveries(now, 2).await.unwrap();
        let ids: Vec<&str> = first.iter().map(|i| i.delivery_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        let rest = store.claim_webhook_deliveries(now, 2).await.unwrap();
        let ids: Vec<&str> = rest.iter().map(|i| i.delivery_id.as_str()).collect();
        assert_eq!(ids, ["c"], "leased rows are not claimed again");
    }
);

store_matrix!(
    queued_delivery_is_reclaimed_after_its_lease,
    |store: Arc<dyn Store>| async move {
        assert!(
            store
                .enqueue_webhook_delivery(&enqueue("d1", b"{\"n\":7}", T0))
                .await
                .unwrap()
        );
        let first = store.claim_webhook_deliveries(T0, 10).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].attempts, 1);
        // The first worker dies. Before its lease ends nobody else takes it.
        let before = T0 + WEBHOOK_LEASE - Duration::seconds(1);
        assert!(
            store
                .claim_webhook_deliveries(before, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let after = T0 + WEBHOOK_LEASE;
        let second = store.claim_webhook_deliveries(after, 10).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].attempts, 2);
        assert_eq!(second[0].body, b"{\"n\":7}".to_vec());
        // The first worker wakes up: its settle is refused.
        assert!(!settle(&store, &first[0], 1, WebhookSettle::Done, after).await);
        assert!(settle(&store, &second[0], 2, WebhookSettle::Done, after).await);
    }
);

store_matrix!(
    retry_waits_and_keeps_the_error,
    |store: Arc<dyn Store>| async move {
        assert!(
            store
                .enqueue_webhook_delivery(&enqueue("d1", b"{}", T0))
                .await
                .unwrap()
        );
        let item = store
            .claim_webhook_deliveries(T0, 10)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(item.last_error, None);
        let at = T0 + Duration::seconds(5);
        let retry = WebhookSettle::Retry {
            at,
            error: "github: 500".into(),
        };
        assert!(settle(&store, &item, 1, retry, T0).await);
        assert!(
            store
                .claim_webhook_deliveries(at - Duration::seconds(1), 10)
                .await
                .unwrap()
                .is_empty()
        );
        let again = store
            .claim_webhook_deliveries(at, 10)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(again.attempts, 2);
        assert_eq!(again.last_error.as_deref(), Some("github: 500"));
        assert!(
            !store
                .enqueue_webhook_delivery(&enqueue("d1", b"{}", at))
                .await
                .unwrap()
        );
    }
);

store_matrix!(dead_delivery_is_done_with_its_error, |store: Arc<
    dyn Store,
>| async move {
    assert!(
        store
            .enqueue_webhook_delivery(&enqueue("d1", b"{}", T0))
            .await
            .unwrap()
    );
    let item = store
        .claim_webhook_deliveries(T0, 10)
        .await
        .unwrap()
        .remove(0);
    let dead = WebhookSettle::Dead {
        error: "gave up".into(),
    };
    assert!(settle(&store, &item, 1, dead.clone(), T0).await);
    assert!(!settle(&store, &item, 1, dead, T0).await, "settled once");
    assert!(
        store
            .claim_webhook_deliveries(T0 + Duration::days(1), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !store
            .enqueue_webhook_delivery(&enqueue("d1", b"{}", T0 + Duration::hours(1)))
            .await
            .unwrap(),
        "a dead delivery is not taken again"
    );
});

store_matrix!(
    prune_keeps_queued_deliveries,
    |store: Arc<dyn Store>| async move {
        // Queued, a dead one, a done one and a legacy claim, all past retention.
        for id in ["queued", "dead", "done"] {
            assert!(
                store
                    .enqueue_webhook_delivery(&enqueue(id, b"{}", T0))
                    .await
                    .unwrap()
            );
        }
        for item in store.claim_webhook_deliveries(T0, 10).await.unwrap() {
            let how = match item.delivery_id.as_str() {
                "dead" => WebhookSettle::Dead {
                    error: "gave up".into(),
                },
                "done" => WebhookSettle::Done,
                _ => WebhookSettle::Retry {
                    at: T0,
                    error: "500".into(),
                },
            };
            assert!(settle(&store, &item, 1, how, T0).await);
        }
        assert!(
            store
                .claim_webhook_delivery("github", "github.com", "legacy", T0)
                .await
                .unwrap()
        );
        let pruned = store
            .prune_webhook_log(T0 + Duration::days(400), 100)
            .await
            .unwrap();
        assert_eq!(pruned, 3, "everything but the queued delivery");
        let left = store
            .claim_webhook_deliveries(T0 + Duration::days(400), 10)
            .await
            .unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].delivery_id, "queued");
        assert_eq!(left[0].body, b"{}".to_vec(), "its body kept");
    }
);

store_matrix!(renew_extends_only_the_holders_live_lease, |store: Arc<
    dyn Store,
>| async move {
    let renew = |attempts: i64, at: OffsetDateTime| {
        let store = store.clone();
        async move {
            store
                .renew_webhook_delivery("github", "github.com", "d1", attempts, at)
                .await
                .unwrap()
        }
    };
    assert!(
        store
            .enqueue_webhook_delivery(&enqueue("d1", b"{}", T0))
            .await
            .unwrap()
    );
    let first = store.claim_webhook_deliveries(T0, 10).await.unwrap();
    assert_eq!(first[0].attempts, 1);
    let beat = T0 + Duration::seconds(90);
    assert!(!renew(2, beat).await, "not this claim's attempts");
    assert!(renew(1, beat).await, "the holder renews");
    assert!(
        store
            .claim_webhook_deliveries(T0 + WEBHOOK_LEASE + Duration::seconds(1), 10)
            .await
            .unwrap()
            .is_empty(),
        "the renewed lease holds past the original expiry"
    );
    // The renewed lease ends at `beat + WEBHOOK_LEASE`; a renew after it never revives it.
    let lapsed = beat + WEBHOOK_LEASE;
    assert!(!renew(1, lapsed).await, "a lapsed lease is not revived");
    let second = store.claim_webhook_deliveries(lapsed, 10).await.unwrap();
    assert_eq!(second[0].attempts, 2, "another worker takes it over");
    assert!(settle(&store, &second[0], 2, WebhookSettle::Done, lapsed).await);
    assert!(!renew(2, lapsed).await, "a settled delivery is not renewed");
});
