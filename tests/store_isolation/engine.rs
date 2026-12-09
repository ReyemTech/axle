use super::*;
use axle::store::{NewEngineWork, PrKey, WorkEnd, WorkReason, WorkState};

pg_scope_matrix!(
    scope_isolation_engine_work,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/isolated".into(),
            number: 7,
        };
        let new = NewEngineWork {
            key: &key,
            reason: WorkReason::Reconcile,
            not_before: T0,
            now: T0,
        };
        let row = a.enqueue_engine_work(&new).await.unwrap();

        // B reuses the natural key without touching A's row, and cannot see, claim or end A's.
        assert!(b.engine_work(&key).await.unwrap().is_none());
        assert!(
            b.claim_engine_work(T0, Duration::minutes(5))
                .await
                .unwrap()
                .is_none()
        );
        let leased = a
            .claim_engine_work(T0, Duration::minutes(5))
            .await
            .unwrap()
            .expect("A claims its row");
        let token = leased.lease_token.unwrap();
        assert!(
            !b.finish_engine_work(row.id, token, WorkEnd::Done, T0)
                .await
                .unwrap()
        );
        let theirs = b.enqueue_engine_work(&new).await.unwrap();
        assert_ne!(theirs.id, row.id);
        assert_eq!(theirs.state, WorkState::Queued);
        assert!(!theirs.requeue);

        // A is unchanged: still leased under its token, and its finish still applies.
        let mine = a.engine_work(&key).await.unwrap().unwrap();
        assert_eq!(mine.id, row.id);
        assert_eq!(mine.state, WorkState::Leased);
        assert!(!mine.requeue);
        assert!(
            a.finish_engine_work(row.id, token, WorkEnd::Done, T0)
                .await
                .unwrap()
        );
        assert!(a.engine_work(&key).await.unwrap().is_none());
        assert!(b.engine_work(&key).await.unwrap().is_some());
    }
);
