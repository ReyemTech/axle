use super::*;
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, ENGINE_PRUNE_BATCH, EngineActionFilter,
    EngineActionWrite, EngineMarkWrite, NewEngineWork, PrKey, ShadowDiffFilter, ShadowDiffWrite,
    ShadowVerdict, SnapshotWrite, WorkEnd, WorkReason, WorkState,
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
            origin: axle::store::WorkOrigin::Reconcile,
            origin_detail: None,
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

pg_scope_matrix!(
    scope_isolation_engine_decisions,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/isolated".into(),
            number: 7,
        };
        let task = uuid::Uuid::now_v7();
        let detail = serde_json::json!({});
        a.record_engine_action(&EngineActionWrite {
            key: &key,
            head_sha: "aaa",
            rule: "ci_note",
            task_id: Some(task),
            decision: DecisionKind::Action,
            action_kind: Some("note_ci_failing"),
            idempotency_key: Some("ci_note:k"),
            reason: "failing",
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Done,
            error_class: None,
            credential: None,
            detail: &detail,
            now: T0,
            source: None,
        })
        .await
        .unwrap();
        assert!(
            a.put_engine_mark(&EngineMarkWrite {
                key: &key,
                head_sha: "aaa",
                rule: "review_round",
                detail: &detail,
                now: T0,
            })
            .await
            .unwrap()
        );
        a.upsert_shadow_diff(&ShadowDiffWrite {
            key: &key,
            head_sha: "aaa",
            rule: "ci_note",
            task_id: Some(task),
            verdict: ShadowVerdict::Match,
            engine_decision: DecisionKind::Action,
            engine_reason: "failing",
            old_reason: "noted",
            engine_kind: None,
            old_kind: None,
            engine_action_id: None,
            now: T0,
        })
        .await
        .unwrap();

        assert!(
            b.list_engine_actions(&EngineActionFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            b.latest_engine_actions_for_task(task)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!b.engine_action_done("ci_note:k").await.unwrap());
        assert!(b.engine_marks(&key).await.unwrap().is_empty());
        assert!(
            b.list_shadow_diffs(&ShadowDiffFilter::default())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(b.shadow_diff_counts().await.unwrap().matches, 0);
        let pruned = b
            .prune_engine_log(T0 + Duration::days(365), ENGINE_PRUNE_BATCH)
            .await
            .unwrap();
        assert_eq!((pruned.actions, pruned.shadow_diffs), (0, 0));
        // A still sees its own.
        assert_eq!(
            a.latest_engine_actions_for_task(task).await.unwrap().len(),
            1
        );
        assert_eq!(a.shadow_diff_counts().await.unwrap().matches, 1);
    }
);

pg_scope_matrix!(
    scope_isolation_engine_health_reads,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        use axle::store::{NewEngineObservation, ObserveOutcome};
        let repo = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/isolated".into(),
            number: 0,
        };
        a.enqueue_engine_work(&NewEngineWork {
            key: &repo,
            reason: WorkReason::Reconcile,
            not_before: T0,
            now: T0,
            origin: axle::store::WorkOrigin::Reconcile,
            origin_detail: None,
        })
        .await
        .unwrap();
        let pr = PrKey {
            number: 7,
            ..repo.clone()
        };
        let json = serde_json::json!({});
        a.upsert_pr_snapshot(&SnapshotWrite {
            key: &pr,
            head_sha: "aaa",
            base_sha: "bbb",
            state: "open",
            draft: false,
            ci: "none",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &json,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: T0,
        })
        .await
        .unwrap();
        let id = uuid::Uuid::now_v7();
        let o = NewEngineObservation {
            id,
            key: &repo,
            reason: WorkReason::Reconcile,
            attempt: 0,
            started_at: T0 - Duration::days(40),
            finished_at: T0 - Duration::days(40),
            duration_ms: 10,
            outcome: ObserveOutcome::Failed,
            error_class: Some("missing_permission"),
            error: Some("no"),
            prs_read: 0,
            written: 0,
            truncated: false,
            source: &axle::store::Source::new(axle::store::WorkOrigin::Reconcile, None),
        };
        a.record_engine_observation(&o).await.unwrap();
        // The same id from B neither shows A's row nor changes it.
        b.record_engine_observation(&o).await.unwrap();

        // B cannot finish (and log under) A's lease.
        let leased = a
            .claim_engine_work(T0, Duration::minutes(5))
            .await
            .unwrap()
            .expect("A claims its row");
        let token = leased.lease_token.unwrap();
        let theirs = NewEngineObservation {
            id: token,
            ..o.clone()
        };
        assert!(
            !b.finish_engine_work_logged(leased.id, token, WorkEnd::Done, T0, &theirs)
                .await
                .unwrap()
        );
        assert!(b.latest_engine_observations().await.unwrap().is_empty());
        assert_eq!(a.latest_engine_observations().await.unwrap().len(), 1);
        assert!(b.list_engine_work(10).await.unwrap().is_empty());
        assert!(b.engine_snapshot_counts().await.unwrap().is_empty());
        assert!(b.latest_engine_observations().await.unwrap().is_empty());
        assert!(
            b.engine_observation_tally(T0 - Duration::days(50))
                .await
                .unwrap()
                .is_empty()
        );
        let pruned = b.prune_engine_log(T0, ENGINE_PRUNE_BATCH).await.unwrap();
        assert_eq!(pruned.observations, 0);

        assert_eq!(a.list_engine_work(10).await.unwrap().len(), 1);
        assert_eq!(a.engine_snapshot_counts().await.unwrap().len(), 1);
        let mine = a.latest_engine_observations().await.unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].id, id);
        assert_eq!(
            a.engine_observation_tally(T0 - Duration::days(50))
                .await
                .unwrap()
                .len(),
            1
        );
    }
);
