use super::*;
use axle::store::{
    NewReviewJob, NewReviewReceipt, ReviewClaimer, ReviewJobEnd, ReviewJobState, ReviewerKind,
    StoreError,
};

pg_scope_matrix!(
    scope_isolation_review_jobs,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let new = NewReviewJob {
            id: uuid::Uuid::now_v7(),
            task_id: w.task.id,
            repo: "acme/isolated",
            number: 7,
            head_sha: "abc",
            base_sha: "base",
            base_ref: "main",
            reviewer: ReviewerKind::Codex,
            exclude_agent: None,
            now: T0,
        };
        let job = w.a.enqueue_review_job(&new).await.unwrap();
        // B cannot queue a job on A's task, see A's job, or claim it.
        assert!(matches!(
            w.b.enqueue_review_job(&NewReviewJob {
                id: uuid::Uuid::now_v7(),
                ..new.clone()
            })
            .await,
            Err(StoreError::NotFound("task"))
        ));
        assert!(w.b.review_job(job.id).await.unwrap().is_none());
        let worker = ReviewClaimer {
            token: TokenId::new(),
            agent: None,
            reviewer: None,
            skip: &[],
            after: None,
        };
        assert!(
            w.b.claim_review_job(worker, T0, Duration::minutes(10))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            w.b.cancel_review_jobs_for_older_heads("acme/isolated", 7, "other", T0)
                .await
                .unwrap(),
            0
        );

        let leased =
            w.a.claim_review_job(worker, T0, Duration::minutes(10))
                .await
                .unwrap()
                .expect("A's worker claims it");
        let token = leased.lease_token.unwrap();
        // B can neither renew, finish nor report on A's lease.
        assert!(
            !w.b.renew_review_job(job.id, token, T0, Duration::minutes(10))
                .await
                .unwrap()
        );
        assert!(
            !w.b.finish_review_job(job.id, token, ReviewJobEnd::Done, T0)
                .await
                .unwrap()
        );
        let receipt = NewReviewReceipt {
            id: uuid::Uuid::now_v7(),
            job_id: job.id,
            lease_token: token,
            reviewer_version: "codex",
            host: HOST,
            findings: "[]",
            max_severity: None,
            clean: true,
            now: T0,
        };
        assert!(w.b.insert_review_receipt(&receipt).await.unwrap().is_none());
        let kept = w.a.insert_review_receipt(&receipt).await.unwrap().unwrap();
        assert!(
            w.b.list_review_receipts("acme/isolated", 7, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            w.a.list_review_receipts("acme/isolated", 7, Some("abc"))
                .await
                .unwrap(),
            vec![kept]
        );
        assert_eq!(
            w.a.review_job(job.id).await.unwrap().unwrap().state,
            ReviewJobState::Leased
        );
    }
);
