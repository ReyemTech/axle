use super::*;
use axle::domain::Billing;
use axle::store::{NewUsage, Priced, Pricer, UsageBatch, UsageCounts, UsageFilter, UsageGroup};

struct NoPrice;

impl Pricer for NoPrice {
    fn price(&self, _: &str, _: Option<&str>, _: &UsageCounts) -> Option<Priced> {
        None
    }
}

fn record() -> NewUsage {
    NewUsage {
        key: "turn-1".into(),
        model: "claude-opus-5-5".into(),
        counts: UsageCounts {
            input: 100,
            output: 10,
            ..UsageCounts::default()
        },
        speed: None,
        billing: Billing::Subscription,
        occurred_at: T0,
        task: None,
    }
}

pg_scope_matrix!(
    scope_isolation_usage,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let records = [record()];
        let written =
            w.a.insert_usage(
                &UsageBatch {
                    session: w.me.session.id,
                    agent: &w.me.agent,
                    token: w.token,
                    parser: "test",
                    harness_session_id: None,
                    records: &records,
                    now: T0,
                },
                &NoPrice,
            )
            .await
            .unwrap();
        assert_eq!(written.inserted, 1);
        let filter = UsageFilter::default();
        let summary = w.a.usage_summary(&filter, UsageGroup::Total).await.unwrap();
        assert!(w.b.get_usage(HARNESS, "turn-1").await.unwrap().is_none());
        assert!(
            w.b.usage_summary(&filter, UsageGroup::Total)
                .await
                .unwrap()
                .iter()
                .all(|r| r.input == 0.0),
        );
        assert!(
            w.b.usage_to_reprice(None, false, None, 10)
                .await
                .unwrap()
                .is_empty()
        );

        // The same dedupe key in B is not a duplicate there.
        let mine = w.b_session().await;
        let written =
            w.b.insert_usage(
                &UsageBatch {
                    session: mine.session.id,
                    agent: &mine.agent,
                    token: mine.session.token_id,
                    parser: "test",
                    harness_session_id: None,
                    records: &records,
                    now: T0,
                },
                &NoPrice,
            )
            .await
            .unwrap();
        assert_eq!((written.inserted, written.duplicate), (1, 0));
        assert_eq!(
            w.a.usage_summary(&filter, UsageGroup::Total).await.unwrap(),
            summary
        );
    }
);
