use super::*;
use axle::store::{WebhookOutcome, WebhookRecord, webhook_day};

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

        // A is unchanged.
        assert_eq!(a.webhook_health("github", since).await.unwrap().len(), 1);
        assert!(
            !a.claim_webhook_delivery("github", "github.com", "d-1", T0)
                .await
                .unwrap()
        );
    }
);
