//! Review jobs and receipts (the local reviewer fallback): enqueue is idempotent per active
//! head, a claim is one guarded statement that never hands a job to its author's agent or
//! tokens, leases renew, finish and lapse on their token, a push cancels the older heads,
//! and a receipt is accepted only under the job's live lease.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{Eligibility, ProjectId, SessionId, Task, TokenId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::store::{
    NewReviewJob, NewReviewReceipt, REVIEW_JOB_MAX_AGE, ReviewClaimer, ReviewJob, ReviewJobEnd,
    ReviewJobState, ReviewerKind, Store, StoreError, StuckEffectsQuery,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";
const REPO: &str = "reyemtech/axle";
const LEASE: Duration = Duration::minutes(10);

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    svc: Arc<TaskService>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = Arc::new(TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        Self { store, clock, svc }
    }

    /// A session of agent (`host`, `harness`) under a token of its own, or `token`.
    async fn session(&self, host: &str, harness: &str, token: Option<TokenId>) -> Resolved {
        let token = match token {
            Some(t) => t,
            None => common::token(&*self.store).await,
        };
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                folder: None,
                host: host.into(),
                harness: harness.into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    /// A task `by` created and claimed.
    async fn claimed(&self, by: &Resolved) -> Task {
        let t = self
            .svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: project_of(by),
                    title: "review me".into(),
                    eligibility: Eligibility::default(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        match self.svc.claim(by, t.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }

    async fn enqueue(&self, task: &Task, number: i64, head: &str, at: OffsetDateTime) -> ReviewJob {
        self.store
            .enqueue_review_job(&job(task, number, head, at))
            .await
            .unwrap()
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

fn job<'a>(task: &Task, number: i64, head: &'a str, at: OffsetDateTime) -> NewReviewJob<'a> {
    NewReviewJob {
        id: Uuid::now_v7(),
        task_id: task.id,
        repo: REPO,
        number,
        head_sha: head,
        base_sha: "base0",
        base_ref: "main",
        reviewer: ReviewerKind::Codex,
        exclude_agent: None,
        now: at,
    }
}

/// A reviewer worker over `/v1`: a token of its own and no agent.
async fn worker(store: &dyn Store) -> ReviewClaimer<'static> {
    ReviewClaimer {
        token: common::token(store).await,
        agent: None,
        reviewer: None,
        skip: &[],
        after: None,
    }
}

fn receipt<'a>(
    job: &ReviewJob,
    token: Uuid,
    findings: &'a str,
    at: OffsetDateTime,
) -> NewReviewReceipt<'a> {
    NewReviewReceipt {
        id: Uuid::now_v7(),
        job_id: job.id,
        lease_token: token,
        reviewer_version: "codex 0.50.0",
        host: "reviewer-box",
        findings,
        max_severity: Some("P2"),
        clean: true,
        now: at,
    }
}

store_matrix!(enqueue_is_idempotent_per_active_head, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store.clone());
    let author = env.session("laptop", "claude-code", None).await;
    let task = env.claimed(&author).await;

    let first = env.enqueue(&task, 7, "head1", T0).await;
    assert_eq!(first.state, ReviewJobState::Queued);
    assert_eq!(first.attempts, 0);
    assert_eq!(first.task_id, task.id);
    assert_eq!((first.repo.as_str(), first.number), (REPO, 7));
    assert_eq!(first.reviewer, ReviewerKind::Codex);
    assert_eq!(first.base_ref, "main");
    assert!(first.lease_token.is_none() && first.lease_holder.is_none());
    // No author named: the task's claimer is excluded.
    assert_eq!(first.exclude_agent, Some(author.agent.id));
    assert_eq!(
        store.review_job(first.id).await.unwrap(),
        Some(first.clone())
    );

    // The same head again: the same job, unchanged.
    let again = env
        .enqueue(&task, 7, "head1", T0 + Duration::minutes(1))
        .await;
    assert_eq!(again, first);

    // Still the same while it is leased.
    let w = worker(&*store).await;
    let leased = store.claim_review_job(w, T0, LEASE).await.unwrap().unwrap();
    assert_eq!(leased.id, first.id);
    assert_eq!(env.enqueue(&task, 7, "head1", T0).await.id, first.id);

    // Another head, or another PR, is another job.
    let other_head = env.enqueue(&task, 7, "head2", T0).await;
    assert_ne!(other_head.id, first.id);
    let other_pr = env.enqueue(&task, 8, "head1", T0).await;
    assert_ne!(other_pr.id, first.id);

    // Once the job is finished, the head may be queued again.
    let token = leased.lease_token.unwrap();
    assert!(
        store
            .finish_review_job(first.id, token, ReviewJobEnd::Failed, T0)
            .await
            .unwrap()
    );
    let retry = env
        .enqueue(&task, 7, "head1", T0 + Duration::minutes(2))
        .await;
    assert_ne!(retry.id, first.id);
    assert_eq!(retry.state, ReviewJobState::Queued);

    // An explicit author wins over the claimer.
    let someone = env.session("desk", "codex", None).await;
    let mut j = job(&task, 9, "head1", T0);
    j.exclude_agent = Some(someone.agent.id);
    let named = store.enqueue_review_job(&j).await.unwrap();
    assert_eq!(named.exclude_agent, Some(someone.agent.id));

    // An unknown task is refused.
    let mut ghost = job(&task, 10, "head1", T0);
    ghost.task_id = axle::domain::TaskId::new();
    assert!(matches!(
        store.enqueue_review_job(&ghost).await,
        Err(StoreError::NotFound("task"))
    ));
});

store_matrix!(claim_never_hands_a_job_to_its_author, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store.clone());
    let author = env.session("laptop", "claude-code", None).await;
    let task = env.claimed(&author).await;
    let queued = env.enqueue(&task, 7, "head1", T0).await;

    // The author's own agent, under its own token or any other.
    let own = ReviewClaimer {
        token: author.session.token_id,
        agent: Some(author.agent.id),
        reviewer: None,
        skip: &[],
        after: None,
    };
    assert!(
        store
            .claim_review_job(own, T0, LEASE)
            .await
            .unwrap()
            .is_none()
    );
    let fresh = common::token(&*store).await;
    let own_fresh = ReviewClaimer {
        token: fresh,
        agent: Some(author.agent.id),
        reviewer: None,
        skip: &[],
        after: None,
    };
    assert!(
        store
            .claim_review_job(own_fresh, T0, LEASE)
            .await
            .unwrap()
            .is_none()
    );
    // A token the author's sessions use, with no agent (a worker over `/v1`) or another
    // agent's session (same machine, same token).
    let bare = ReviewClaimer {
        token: author.session.token_id,
        agent: None,
        reviewer: None,
        skip: &[],
        after: None,
    };
    assert!(
        store
            .claim_review_job(bare, T0, LEASE)
            .await
            .unwrap()
            .is_none()
    );
    let neighbour = env
        .session("laptop", "codex", Some(author.session.token_id))
        .await;
    let shared = ReviewClaimer {
        token: author.session.token_id,
        agent: Some(neighbour.agent.id),
        reviewer: None,
        skip: &[],
        after: None,
    };
    assert!(
        store
            .claim_review_job(shared, T0, LEASE)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.review_job(queued.id).await.unwrap().unwrap().state,
        ReviewJobState::Queued
    );

    // Another agent under its own token may.
    let reviewer = env.session("desk", "codex", None).await;
    let other = ReviewClaimer {
        token: reviewer.session.token_id,
        agent: Some(reviewer.agent.id),
        reviewer: None,
        skip: &[],
        after: None,
    };
    let got = store
        .claim_review_job(other, T0, LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, queued.id);
    assert_eq!(got.lease_holder, Some(reviewer.session.token_id));

    // A job with no author is anyone's, the author's token included.
    let mut open = job(&task, 8, "head1", T0 + Duration::seconds(1));
    open.exclude_agent = None;
    let unclaimed = env.session("box", "opencode", None).await;
    let free_task = env
        .svc
        .create(
            Caller::Agent(&unclaimed),
            NewTask {
                project_id: project_of(&unclaimed),
                title: "nobody holds me".into(),
                eligibility: Eligibility::default(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    open.task_id = free_task.id;
    let anyone = store.enqueue_review_job(&open).await.unwrap();
    assert_eq!(anyone.exclude_agent, None);
    let got = store
        .claim_review_job(own, T0 + Duration::seconds(1), LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, anyone.id);
});

store_matrix!(
    claim_filters_by_reviewer_and_skips_tried_jobs,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let author = env.session("author", "codex", None).await;
        let task = env.claimed(&author).await;
        let codex = env.enqueue(&task, 7, "codex-head", T0).await;
        let mut claude_job = job(&task, 8, "claude-head", T0);
        claude_job.reviewer = ReviewerKind::Claude;
        let claude = store.enqueue_review_job(&claude_job).await.unwrap();
        let token = common::token(&*store).await;

        let filtered = store
            .claim_review_job(
                ReviewClaimer {
                    token,
                    agent: None,
                    reviewer: Some(ReviewerKind::Claude),
                    skip: &[],
                    after: None,
                },
                T0,
                LEASE,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(filtered.id, claude.id);

        // A skipped job is not handed out, even when it is the oldest left.
        let skipping = ReviewClaimer {
            token,
            agent: None,
            reviewer: None,
            skip: &[codex.id],
            after: None,
        };
        assert!(
            store
                .claim_review_job(skipping, T0, LEASE)
                .await
                .unwrap()
                .is_none()
        );

        let omitted = store
            .claim_review_job(
                ReviewClaimer {
                    token,
                    agent: None,
                    reviewer: None,
                    skip: &[],
                    after: None,
                },
                T0,
                LEASE,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(omitted.id, codex.id);
    }
);

store_matrix!(release_returns_a_live_lease_to_the_queue, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store.clone());
    let author = env.session("laptop", "claude-code", None).await;
    let task = env.claimed(&author).await;
    let queued = env.enqueue(&task, 7, "head1", T0).await;
    let a = worker(&*store).await;
    let b = worker(&*store).await;
    let held = store.claim_review_job(a, T0, LEASE).await.unwrap().unwrap();
    let lease = held.lease_token.unwrap();
    let t1 = T0 + Duration::minutes(1);

    // Only under its lease token.
    assert!(
        !store
            .release_review_job(queued.id, Uuid::now_v7(), t1)
            .await
            .unwrap()
    );
    assert!(
        store
            .release_review_job(queued.id, lease, t1)
            .await
            .unwrap()
    );
    let released = store.review_job(queued.id).await.unwrap().unwrap();
    assert_eq!(released.state, ReviewJobState::Queued);
    assert_eq!(released.lease_token, None);
    assert_eq!(released.lease_until, None);
    assert_eq!(released.attempts, 0, "a release gives the attempt back");
    assert_eq!(released.updated_at, t1);
    // Once: the lease is gone, so a renewal or second release fails.
    assert!(
        !store
            .release_review_job(queued.id, lease, t1)
            .await
            .unwrap()
    );
    assert!(
        !store
            .renew_review_job(queued.id, lease, t1, LEASE)
            .await
            .unwrap()
    );

    // Claimable again at once, by another worker.
    let again = store.claim_review_job(b, t1, LEASE).await.unwrap().unwrap();
    assert_eq!(again.id, queued.id);
    assert_eq!(again.attempts, 1);
    assert_eq!(again.lease_holder, Some(b.token));

    // A lapsed lease cannot be released.
    let lapsed = t1 + LEASE + Duration::seconds(1);
    assert!(
        !store
            .release_review_job(queued.id, again.lease_token.unwrap(), lapsed)
            .await
            .unwrap()
    );
    // A finished job neither.
    let mine = store
        .claim_review_job(a, lapsed, LEASE)
        .await
        .unwrap()
        .unwrap();
    let mine_lease = mine.lease_token.unwrap();
    assert!(
        store
            .finish_review_job(mine.id, mine_lease, ReviewJobEnd::Done, lapsed)
            .await
            .unwrap()
    );
    assert!(
        !store
            .release_review_job(mine.id, mine_lease, lapsed)
            .await
            .unwrap()
    );
    assert_eq!(
        store.review_job(mine.id).await.unwrap().unwrap().state,
        ReviewJobState::Done
    );
});

store_matrix!(
    lease_renews_finishes_and_lapses_on_its_token,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let older = env.enqueue(&task, 7, "head1", T0).await;
        let newer = env
            .enqueue(&task, 8, "head1", T0 + Duration::seconds(1))
            .await;
        let a = worker(&*store).await;
        let b = worker(&*store).await;

        // Oldest first.
        let first = store.claim_review_job(a, T0, LEASE).await.unwrap().unwrap();
        assert_eq!(first.id, older.id);
        assert_eq!(first.state, ReviewJobState::Leased);
        assert_eq!(first.attempts, 1);
        assert_eq!(first.lease_until, Some(T0 + LEASE));
        assert_eq!(first.lease_holder, Some(a.token));
        let token_a = first.lease_token.unwrap();
        let second = store
            .claim_review_job(b, T0 + Duration::seconds(1), LEASE)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.id, newer.id);
        // Both held: nothing left.
        assert!(
            store
                .claim_review_job(b, T0, LEASE)
                .await
                .unwrap()
                .is_none()
        );

        // Renewing needs the token.
        let t1 = T0 + Duration::minutes(5);
        assert!(
            !store
                .renew_review_job(first.id, Uuid::now_v7(), t1, LEASE)
                .await
                .unwrap()
        );
        assert!(
            store
                .renew_review_job(first.id, token_a, t1, LEASE)
                .await
                .unwrap()
        );
        let renewed = store.review_job(first.id).await.unwrap().unwrap();
        assert_eq!(renewed.lease_until, Some(t1 + LEASE));
        assert_eq!(renewed.updated_at, t1);

        // At the old deadline it is still held; past the new one, another worker takes it.
        assert!(
            store
                .claim_review_job(b, T0 + LEASE + Duration::seconds(1), LEASE)
                .await
                .unwrap()
                .map(|j| j.id)
                != Some(first.id)
        );
        let lapse = t1 + LEASE + Duration::seconds(1);
        let taken = store
            .claim_review_job(b, lapse, LEASE)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taken.id, first.id);
        assert_eq!(taken.attempts, 2);
        assert_eq!(taken.lease_holder, Some(b.token));
        let token_b = taken.lease_token.unwrap();
        assert_ne!(token_b, token_a);

        // The lapsed holder can neither renew nor finish.
        assert!(
            !store
                .renew_review_job(first.id, token_a, lapse, LEASE)
                .await
                .unwrap()
        );
        assert!(
            !store
                .finish_review_job(first.id, token_a, ReviewJobEnd::Done, lapse)
                .await
                .unwrap()
        );
        assert!(
            store
                .finish_review_job(first.id, token_b, ReviewJobEnd::Done, lapse)
                .await
                .unwrap()
        );
        let done = store.review_job(first.id).await.unwrap().unwrap();
        assert_eq!(done.state, ReviewJobState::Done);
        assert_eq!(done.lease_until, None);
        // Finished is final: no second finish, no renew, never claimed again.
        assert!(
            !store
                .finish_review_job(first.id, token_b, ReviewJobEnd::Failed, lapse)
                .await
                .unwrap()
        );
        assert!(
            !store
                .renew_review_job(first.id, token_b, lapse, LEASE)
                .await
                .unwrap()
        );
        let later = lapse + Duration::hours(1);
        let next = store.claim_review_job(a, later, LEASE).await.unwrap();
        assert_ne!(next.map(|j| j.id), Some(first.id));
    }
);

store_matrix!(
    racing_claimers_get_one_job_each,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let mut queued = Vec::new();
        for n in 0..4 {
            queued.push(
                env.enqueue(&task, n, "head1", T0 + Duration::seconds(n))
                    .await
                    .id,
            );
        }
        let mut workers = Vec::new();
        for _ in 0..10 {
            workers.push(worker(&*store).await);
        }
        let handles: Vec<_> = workers
            .into_iter()
            .map(|w| {
                let store = store.clone();
                tokio::spawn(async move {
                    store
                        .claim_review_job(w, T0 + Duration::seconds(3), LEASE)
                        .await
                        .unwrap()
                })
            })
            .collect();
        let mut got = Vec::new();
        for h in handles {
            if let Some(j) = h.await.unwrap() {
                assert_eq!(j.attempts, 1, "claimed once");
                got.push(j.id);
            }
        }
        got.sort();
        queued.sort();
        assert_eq!(got, queued, "each job to exactly one claimer");
    }
);

store_matrix!(
    a_push_cancels_older_heads,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let a = env.enqueue(&task, 7, "head1", T0).await;
        let w = worker(&*store).await;
        let leased = store.claim_review_job(w, T0, LEASE).await.unwrap().unwrap();
        assert_eq!(leased.id, a.id);
        let b = env.enqueue(&task, 7, "head2", T0).await;
        let current = env.enqueue(&task, 7, "head3", T0).await;
        let other_pr = env.enqueue(&task, 8, "head1", T0).await;

        let t1 = T0 + Duration::minutes(1);
        assert_eq!(
            store
                .cancel_review_jobs_for_older_heads(REPO, 7, "head3", t1)
                .await
                .unwrap(),
            2
        );
        for (id, want) in [
            (a.id, ReviewJobState::Cancelled),
            (b.id, ReviewJobState::Cancelled),
            (current.id, ReviewJobState::Queued),
            (other_pr.id, ReviewJobState::Queued),
        ] {
            let j = store.review_job(id).await.unwrap().unwrap();
            assert_eq!(j.state, want, "{id}");
        }
        let cancelled = store.review_job(a.id).await.unwrap().unwrap();
        assert_eq!(cancelled.updated_at, t1);
        assert_eq!(cancelled.lease_until, None);
        // The cancelled lease's holder can no longer finish or report.
        let token = leased.lease_token.unwrap();
        assert!(
            !store
                .finish_review_job(a.id, token, ReviewJobEnd::Done, t1)
                .await
                .unwrap()
        );
        assert!(
            store
                .insert_review_receipt(&receipt(&leased, token, "[]", t1))
                .await
                .unwrap()
                .is_none()
        );
        // Nothing left to cancel; finished jobs are not touched.
        assert_eq!(
            store
                .cancel_review_jobs_for_older_heads(REPO, 7, "head3", t1)
                .await
                .unwrap(),
            0
        );
    }
);

store_matrix!(
    receipts_need_the_live_lease,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let queued = env.enqueue(&task, 7, "head1", T0).await;
        let findings = r#"[{"severity":"P2","title":"nit","path":"src/a.rs","line":3}]"#;

        // Not leased yet: refused.
        assert!(
            store
                .insert_review_receipt(&receipt(&queued, Uuid::now_v7(), findings, T0))
                .await
                .unwrap()
                .is_none()
        );
        let w = worker(&*store).await;
        let job = store.claim_review_job(w, T0, LEASE).await.unwrap().unwrap();
        let token = job.lease_token.unwrap();
        // Another token: refused.
        assert!(
            store
                .insert_review_receipt(&receipt(&job, Uuid::now_v7(), findings, T0))
                .await
                .unwrap()
                .is_none()
        );

        let t1 = T0 + Duration::minutes(3);
        let r = store
            .insert_review_receipt(&receipt(&job, token, findings, t1))
            .await
            .unwrap()
            .expect("accepted under the lease");
        assert_eq!(r.job_id, job.id);
        assert_eq!(r.task_id, task.id);
        assert_eq!((r.repo.as_str(), r.number), (REPO, 7));
        assert_eq!(
            (r.head_sha.as_str(), r.base_sha.as_str()),
            ("head1", "base0")
        );
        assert_eq!(r.reviewer, ReviewerKind::Codex);
        assert_eq!(r.reviewer_version, "codex 0.50.0");
        assert_eq!(r.token_id, w.token, "the lease holder");
        assert_eq!(r.host, "reviewer-box");
        assert_eq!(r.max_severity.as_deref(), Some("P2"));
        assert!(r.clean);
        assert_eq!(r.created_at, t1);
        let parsed: serde_json::Value = serde_json::from_str(&r.findings).unwrap();
        assert_eq!(
            parsed,
            serde_json::from_str::<serde_json::Value>(findings).unwrap()
        );

        // A second receipt under the same lease is kept too (append-only).
        let mut blocking = receipt(&job, token, "[]", t1 + Duration::seconds(1));
        blocking.clean = false;
        blocking.max_severity = None;
        let r2 = store
            .insert_review_receipt(&blocking)
            .await
            .unwrap()
            .unwrap();
        assert!(!r2.clean);
        assert_eq!(r2.max_severity, None);

        // Once finished, refused.
        assert!(
            store
                .finish_review_job(job.id, token, ReviewJobEnd::Done, t1)
                .await
                .unwrap()
        );
        assert!(
            store
                .insert_review_receipt(&receipt(&job, token, "[]", t1))
                .await
                .unwrap()
                .is_none()
        );

        // A receipt on another head of the same PR.
        let next = env.enqueue(&task, 7, "head2", t1).await;
        let job2 = store.claim_review_job(w, t1, LEASE).await.unwrap().unwrap();
        assert_eq!(job2.id, next.id);
        let r3 = store
            .insert_review_receipt(&receipt(
                &job2,
                job2.lease_token.unwrap(),
                "[]",
                t1 + Duration::seconds(2),
            ))
            .await
            .unwrap()
            .unwrap();

        let all = store.list_review_receipts(REPO, 7, None).await.unwrap();
        assert_eq!(
            all.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![r.id, r2.id, r3.id],
            "oldest first"
        );
        assert_eq!(all[0], r);
        let head1 = store
            .list_review_receipts(REPO, 7, Some("head1"))
            .await
            .unwrap();
        assert_eq!(
            head1.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![r.id, r2.id]
        );
        let head2 = store
            .list_review_receipts(REPO, 7, Some("head2"))
            .await
            .unwrap();
        assert_eq!(head2.iter().map(|r| r.id).collect::<Vec<_>>(), vec![r3.id]);
        assert!(
            store
                .list_review_receipts(REPO, 8, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_review_receipts("other/repo", 7, None)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    review_jobs_mirror_queue_retry_and_terminal_states,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let queued = env.enqueue(&task, 7, "head1", T0).await;
        let stuck = store
            .list_stuck_effects(StuckEffectsQuery {
                now: T0,
                limit: 100,
            })
            .await
            .unwrap();
        let effect = stuck.iter().find(|e| e.id == queued.id).unwrap();
        assert_eq!(effect.kind, "review_job");
        assert_eq!(effect.payload_ref, format!("review_job:{}", queued.id));
        assert_eq!(effect.max_attempts, 8);

        let w = worker(&*store).await;
        let first = store.claim_review_job(w, T0, LEASE).await.unwrap().unwrap();
        assert_eq!(first.attempts, 1);
        assert!(
            store
                .list_stuck_effects(StuckEffectsQuery {
                    now: T0,
                    limit: 100
                })
                .await
                .unwrap()
                .iter()
                .all(|e| e.id != queued.id)
        );
        let lapse = T0 + LEASE + Duration::seconds(1);
        let second = store
            .claim_review_job(w, lapse, LEASE)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.id, queued.id);
        assert_eq!(second.attempts, 2);
        assert!(
            !store
                .finish_review_job(
                    queued.id,
                    first.lease_token.unwrap(),
                    ReviewJobEnd::Done,
                    lapse,
                )
                .await
                .unwrap()
        );
        assert!(
            store
                .finish_review_job(
                    queued.id,
                    second.lease_token.unwrap(),
                    ReviewJobEnd::Failed,
                    lapse,
                )
                .await
                .unwrap()
        );
        assert!(
            store
                .list_stuck_effects(StuckEffectsQuery {
                    now: lapse + LEASE,
                    limit: 100,
                })
                .await
                .unwrap()
                .iter()
                .all(|e| e.id != queued.id)
        );
    }
);

// `after` hands out only jobs later in claim order than the named one.
store_matrix!(claim_after_moves_past_the_cursor, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store.clone());
    let author = env.session("laptop", "claude-code", None).await;
    let task = env.claimed(&author).await;
    let w = worker(&*store).await;
    let a = env.enqueue(&task, 1, "a", T0).await;
    let b = env.enqueue(&task, 2, "b", T0 + Duration::seconds(1)).await;
    let t1 = T0 + Duration::seconds(1);
    let past = |id| ReviewClaimer {
        after: Some(id),
        ..w
    };
    let got = store
        .claim_review_job(past(a.id), t1, LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, b.id, "the older job is behind the cursor");
    assert!(
        store
            .claim_review_job(past(b.id), t1, LEASE)
            .await
            .unwrap()
            .is_none()
    );
    // Without it, the claim starts from the head again.
    let head = store.claim_review_job(w, t1, LEASE).await.unwrap().unwrap();
    assert_eq!(head.id, a.id);
});

// A queued job no worker takes within REVIEW_JOB_MAX_AGE fails at the next claim, its queue
// row dead as `unclaimed`; a younger job and one under a live lease are left alone.
store_matrix!(unclaimed_job_fails_after_max_age, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store.clone());
    let author = env.session("laptop", "claude-code", None).await;
    let task = env.claimed(&author).await;
    let w = worker(&*store).await;

    // Claimed once and released: back in the queue, unclaimed since.
    let old = env.enqueue(&task, 1, "old", T0).await;
    let first = store.claim_review_job(w, T0, LEASE).await.unwrap().unwrap();
    assert_eq!(first.id, old.id);
    let t1 = T0 + Duration::minutes(1);
    assert!(
        store
            .release_review_job(old.id, first.lease_token.unwrap(), t1)
            .await
            .unwrap()
    );

    // Under a lease that outlives the age limit.
    let held = env.enqueue(&task, 2, "held", t1).await;
    let skip_old = [old.id];
    let leased = store
        .claim_review_job(
            ReviewClaimer {
                skip: &skip_old,
                after: None,
                ..w
            },
            t1,
            Duration::hours(48),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(leased.id, held.id);

    let young = env
        .enqueue(&task, 3, "young", T0 + Duration::hours(1))
        .await;
    let at = T0 + REVIEW_JOB_MAX_AGE;
    let skip_young = [young.id];
    assert!(
        store
            .claim_review_job(
                ReviewClaimer {
                    skip: &skip_young,
                    after: None,
                    ..w
                },
                at,
                LEASE
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.review_job(old.id).await.unwrap().unwrap().state,
        ReviewJobState::Failed
    );
    let stuck = store
        .list_stuck_effects(StuckEffectsQuery {
            now: at,
            limit: 100,
        })
        .await
        .unwrap();
    let effect = stuck.iter().find(|e| e.id == old.id).unwrap();
    assert_eq!(effect.state, "dead");
    assert_eq!(effect.last_error_class.as_deref(), Some("unclaimed"));

    let still = store.review_job(held.id).await.unwrap().unwrap();
    assert_eq!(still.state, ReviewJobState::Leased);
    assert_eq!(still.lease_token, leased.lease_token);
    assert_eq!(still.lease_until, leased.lease_until);

    let next = store.claim_review_job(w, at, LEASE).await.unwrap().unwrap();
    assert_eq!(next.id, young.id);
});

store_matrix!(
    review_job_lease_exhaustion_dead_letters_then_manual_retry_reopens,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let queued = env.enqueue(&task, 8, "head8", T0).await;
        let w = worker(&*store).await;
        let mut now = T0;
        for attempt in 1..=8 {
            let job = store
                .claim_review_job(w, now, Duration::seconds(1))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job.id, queued.id);
            assert_eq!(job.attempts, attempt);
            now += Duration::seconds(2);
        }
        assert!(
            store
                .claim_review_job(w, now, Duration::seconds(1))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.review_job(queued.id).await.unwrap().unwrap().state,
            ReviewJobState::Failed
        );
        let stuck = store
            .list_stuck_effects(StuckEffectsQuery { now, limit: 100 })
            .await
            .unwrap();
        assert!(
            stuck
                .iter()
                .any(|effect| effect.id == queued.id && effect.state == "dead")
        );

        assert!(store.retry_dead_effect(queued.id, now).await.unwrap());
        let retried = store
            .claim_review_job(w, now, Duration::seconds(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried.id, queued.id);
        assert_eq!(retried.attempts, 1);
        assert!(
            store
                .finish_review_job(
                    queued.id,
                    retried.lease_token.unwrap(),
                    ReviewJobEnd::Done,
                    now
                )
                .await
                .unwrap()
        );
    }
);

// The legacy `review_jobs` lease columns are a mirror older pods write: a claim, a renewal,
// a receipt and a finish follow the effects queue whatever they hold.
store_matrix_raw!(
    review_job_legacy_columns_are_not_fences,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let queued = env.enqueue(&task, 7, "legacy", T0).await;
        let stale = Uuid::now_v7();
        raw.execute(&format!(
            "UPDATE review_jobs SET lease_token = '{stale}', lease_until = '2099-01-01T00:00:00Z', \
             attempts = 50 WHERE id = '{}'",
            queued.id
        ))
        .await;
        let w = worker(&*store).await;
        let got = store.claim_review_job(w, T0, LEASE).await.unwrap().unwrap();
        assert_eq!((got.id, got.attempts), (queued.id, 1));
        assert_eq!(got.lease_until, Some(T0 + LEASE));
        let token = got.lease_token.unwrap();
        assert_ne!(token, stale);
        // The mirror now names the stale token and a lapsed lease: neither moves the job.
        raw.execute(&format!(
            "UPDATE review_jobs SET lease_token = '{stale}', lease_until = '2000-01-01T00:00:00Z' \
             WHERE id = '{}'",
            queued.id
        ))
        .await;
        let t1 = T0 + Duration::minutes(1);
        assert!(
            store
                .claim_review_job(w, t1, LEASE)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .renew_review_job(queued.id, stale, t1, LEASE)
                .await
                .unwrap()
        );
        assert!(
            store
                .insert_review_receipt(&receipt(&got, stale, "[]", t1))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .finish_review_job(queued.id, stale, ReviewJobEnd::Done, t1)
                .await
                .unwrap()
        );
        assert!(
            store
                .finish_review_job(queued.id, token, ReviewJobEnd::Done, t1)
                .await
                .unwrap()
        );
        assert!(
            !store
                .finish_review_job(queued.id, token, ReviewJobEnd::Done, t1)
                .await
                .unwrap(),
            "it settles once"
        );
        assert_eq!(
            store.review_job(queued.id).await.unwrap().unwrap().state,
            ReviewJobState::Done
        );
    }
);

// Without the legacy mirror trigger (dropped by the contract step), a queued review job
// still schedules its effect.
store_matrix_raw!(
    review_job_explicit_enqueue_without_trigger,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let drop = if raw.is_sqlite() {
            "DROP TRIGGER review_jobs_effect_insert"
        } else {
            "DROP TRIGGER review_jobs_effect_insert ON review_jobs"
        };
        raw.execute_raw(drop).await.unwrap();
        let env = Env::new(store.clone());
        let author = env.session("laptop", "claude-code", None).await;
        let task = env.claimed(&author).await;
        let queued = env.enqueue(&task, 7, "no-trigger", T0).await;
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM effects_queue WHERE id = '{}' AND kind = 'review_job' \
                 AND state = 'pending'",
                queued.id
            ))
            .await,
            1
        );
        let w = worker(&*store).await;
        let got = store.claim_review_job(w, T0, LEASE).await.unwrap().unwrap();
        assert_eq!(got.id, queued.id);
    }
);
