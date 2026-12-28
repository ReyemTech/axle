use super::*;
use axle::store::{WebhookEnqueue, WebhookOutcome, WebhookRecord, WebhookSettle, webhook_day};

pg_scope_matrix!(
    scope_isolation_webhooks,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        assert!(
            a.claim_webhook_delivery("github", "github.com", "d-1", T0)
                .await
                .unwrap()
        );
        a.record_webhook(&WebhookRecord {
            forge: "github",
            host: "github.com",
            source: "42",
            event: Some("push"),
            outcome: WebhookOutcome::Accepted,
            now: T0,
        })
        .await
        .unwrap();
        let since = webhook_day(T0);

        // B sees none of A's buckets, and A's delivery id is free in B.
        assert!(b.webhook_health("github", since).await.unwrap().is_empty());
        assert!(
            b.claim_webhook_delivery("github", "github.com", "d-1", T0)
                .await
                .unwrap()
        );
        assert_eq!(
            b.prune_webhook_log(T0 + time::Duration::days(400), 100)
                .await
                .unwrap(),
            1,
            "B prunes only its own id"
        );

        // A's queued delivery is A's alone: B claims and settles nothing of it.
        let queued = WebhookEnqueue {
            forge: "github",
            host: "github.com",
            delivery_id: "d-q",
            event: "push",
            body: b"{}",
            hook_project: None,
            now: T0,
        };
        assert!(a.enqueue_webhook_delivery(&queued).await.unwrap());
        assert!(b.claim_webhook_deliveries(T0, 10).await.unwrap().is_empty());
        assert!(
            !b.settle_webhook_delivery("github", "github.com", "d-q", 0, &WebhookSettle::Done, T0)
                .await
                .unwrap()
        );
        assert!(
            b.enqueue_webhook_delivery(&queued).await.unwrap(),
            "free in B"
        );
        assert_eq!(a.claim_webhook_deliveries(T0, 10).await.unwrap().len(), 1);

        // A is unchanged.
        assert_eq!(a.webhook_health("github", since).await.unwrap().len(), 1);
        assert!(
            !a.claim_webhook_delivery("github", "github.com", "d-1", T0)
                .await
                .unwrap()
        );
    }
);
