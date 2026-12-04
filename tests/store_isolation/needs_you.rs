use super::*;
use axle::store::NeedsYouHide;

pg_scope_matrix!(
    scope_isolation_needs_you,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let hide = NeedsYouHide {
            card_key: "task:card".into(),
            fingerprint: "fp".into(),
            until: None,
            created_at: T0,
        };
        w.a.set_needs_you_hide(&hide, None).await.unwrap();
        assert!(w.b.needs_you_hides().await.unwrap().is_empty());
        assert!(!w.b.clear_needs_you_hide("task:card", None).await.unwrap());
        assert_eq!(
            w.b.prune_needs_you_hides(std::slice::from_ref(&hide))
                .await
                .unwrap(),
            0
        );
        // The same card key in B is B's own.
        let mine = NeedsYouHide {
            fingerprint: "b".into(),
            ..hide.clone()
        };
        w.b.set_needs_you_hide(&mine, None).await.unwrap();
        assert_eq!(w.b.needs_you_hides().await.unwrap(), vec![mine]);
        assert_eq!(w.a.needs_you_hides().await.unwrap(), vec![hide]);
    }
);
