use super::*;
use axle::store::{AccountKey, LimitReport, LimitSource, LimitWindow};

pg_scope_matrix!(
    scope_isolation_limits,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let key = AccountKey {
            host: HOST.into(),
            harness: "codex".into(),
            account_ref: "acct".into(),
        };
        let report = LimitReport {
            account_name: None,
            key: key.clone(),
            source: LimitSource::CodexAppServer,
            plan: None,
            session: w.me.session.id,
            observed_at: T0,
            received_at: T0,
            windows: vec![LimitWindow {
                minutes: 300,
                used_percent: 42.0,
                resets_at: Some(T0 + Duration::hours(2)),
            }],
        };
        w.a.record_account_limits(&report).await.unwrap();
        let limits = w.a.account_limits(None).await.unwrap();
        assert_eq!(limits.len(), 1);
        assert!(w.b.account_limits(None).await.unwrap().is_empty());
        assert!(w.b.account_limits(Some(HOST)).await.unwrap().is_empty());
        assert!(
            w.b.session_accounts(&[w.me.session.id])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            w.b.sweep_account_limits(T0 + Duration::days(30))
                .await
                .unwrap(),
            0
        );
        assert_eq!(w.a.account_limits(None).await.unwrap(), limits);
        assert_eq!(
            w.a.session_accounts(&[w.me.session.id])
                .await
                .unwrap()
                .len(),
            1
        );
    }
);
