use super::*;
use axle::domain::{CiState, HealthState, MergeMethod, ReviewState};
use axle::store::{CiWrite, PendingPrMerge, ReviewWrite};

pg_scope_matrix!(
    scope_isolation_github,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        super::delivery::link(&w).await;
        let key = "GET /repos/acme/isolated/pulls/7";
        w.a.put_etag(key, "W/a", T0).await.unwrap();
        let until = Some(T0 + Duration::hours(1));
        assert!(
            w.a.set_github_health("token", HealthState::RateLimited, until, T0)
                .await
                .unwrap()
        );
        let health = w.a.github_health().await.unwrap();
        let pr = w.a.task_pr(w.task.id).await.unwrap();

        assert_eq!(w.b.get_etag(key).await.unwrap(), None);
        assert!(w.b.github_health().await.unwrap().is_empty());
        assert!(w.b.reviewed_open_prs().await.unwrap().is_empty());
        assert!(
            w.b.fallback_candidates("acme/isolated")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(w.b.review_findings(w.task.id).await.unwrap().is_empty());

        // Guarded writes on A's task and PR apply nothing.
        let ci =
            w.b.set_ci(&CiWrite {
                task: w.task.id,
                repo: "acme/isolated".into(),
                number: 7,
                head_sha: "abc".into(),
                state: CiState::Failing,
                failing: vec!["build".into()],
                note: None,
                now: T0,
            })
            .await
            .unwrap();
        assert!(ci.is_none());
        assert!(
            !w.b.record_review(&ReviewWrite {
                task: w.task.id,
                number: 7,
                review_state: ReviewState::Approved,
                comment_cursor: 1,
                review_cursor: 1,
                rounds: Some(1),
                repo: "acme/isolated".into(),
                findings: vec![],
                settled: vec![],
                note: None,
                now: T0,
            })
            .await
            .unwrap()
        );
        // An unguarded insert that names A's task: until PR 5's composite foreign keys refuse
        // the reference, B may write a row of its own; A never sees it.
        let _ =
            w.b.start_pr_merge(
                w.task.id,
                &PendingPrMerge {
                    pr_url: super::delivery::PR_URL.into(),
                    uuid: "merge-1".into(),
                    head_sha: "abc".into(),
                    method: MergeMethod::Squash,
                },
            )
            .await;
        assert!(
            !w.b.clear_pr_stack_parent(super::delivery::PR_URL)
                .await
                .unwrap()
        );

        // The same cache key and health scope in B are B's own.
        w.b.put_etag(key, "W/b", T0).await.unwrap();
        assert_eq!(w.a.get_etag(key).await.unwrap().as_deref(), Some("W/a"));
        assert_eq!(w.a.github_health().await.unwrap(), health);
        assert_eq!(w.a.task_pr(w.task.id).await.unwrap(), pr);
        assert!(w.a.pending_pr_merge(w.task.id).await.unwrap().is_none());
    }
);
