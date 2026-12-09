use super::*;
use axle::store::{
    ENGINE_PRUNE_BATCH, NewEngineWork, PrKey, SnapshotWrite, WorkEnd, WorkReason, WorkState,
};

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

pg_scope_matrix!(
    scope_isolation_pr_snapshots,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/isolated".into(),
            number: 7,
        };
        let json = serde_json::json!({ "k": 1 });
        let write = SnapshotWrite {
            key: &key,
            head_sha: "aaa",
            base_sha: "base",
            state: "open",
            draft: false,
            ci: "passing",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &json,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: T0,
        };
        assert!(a.upsert_pr_snapshot(&write).await.unwrap());

        // B sees nothing of A's, its prune deletes nothing, and B can reuse the key.
        assert!(b.pr_snapshot(&key).await.unwrap().is_none());
        assert!(
            b.repo_pr_snapshots("github", "github.com", "acme/isolated")
                .await
                .unwrap()
                .is_empty()
        );
        let pruned = b
            .prune_engine_log(T0 + Duration::days(365), ENGINE_PRUNE_BATCH)
            .await
            .unwrap();
        assert_eq!((pruned.actions, pruned.snapshots), (0, 0));
        assert!(b.upsert_pr_snapshot(&write).await.unwrap());

        // A's row survives B's prune, and A's own prune takes it.
        assert!(a.pr_snapshot(&key).await.unwrap().is_some());
        let pruned = a
            .prune_engine_log(T0 + Duration::days(365), ENGINE_PRUNE_BATCH)
            .await
            .unwrap();
        assert_eq!(pruned.snapshots, 1);
        assert!(a.pr_snapshot(&key).await.unwrap().is_none());
        assert!(b.pr_snapshot(&key).await.unwrap().is_some());
    }
);
