//! The `fleet` store area (plan `2026-12-21-fleets-2-run-queue-and-node.md` §5): queueing,
//! claims, leases, expiry and retries, logs, the session bind, the task reservation and
//! node enrollment, on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    EnrollmentId, EnrollmentKind, EnrollmentPurpose, FleetRunId, Priority, ProjectId, SessionId,
    Task, TaskStatus, TokenId, TokenKind, WaitingOn,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{
    BlockInput, Caller, ClaimOutcome, DoneScope, NewTask, TaskError, TaskService,
};
use axle::store::{
    ClaimOffer, FleetNode, FleetRun, HarnessOffer, HeartbeatReport, LogChunk, NewEnrollment,
    NewRun, NewToken, NodeStatus, QueueRefusal, RunFilter, RunFinish, RunGithubToken, RunPurpose,
    RunStatus, Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-21 12:00 UTC);
const PROJECT: &str = "github.com/acme/app";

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

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self, host: &str, token: TokenId) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    async fn agent(&self, host: &str) -> Resolved {
        self.session(host, common::token(&*self.store).await).await
    }

    async fn task(&self, by: &Resolved, priority: Option<Priority>) -> Task {
        self.svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: project_of(by),
                    title: "fix the flaky test".into(),
                    priority,
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// Enrolls a node by a node code, then reports `capacity` and both harnesses signed in.
    async fn node(&self, name: &str, capacity: u32) -> FleetNode {
        let secret = format!("secret-{name}-{}", uuid::Uuid::now_v7());
        let now = self.now();
        self.store
            .insert_enrollment(&NewEnrollment {
                id: EnrollmentId::new(),
                kind: EnrollmentKind::Code,
                purpose: EnrollmentPurpose::Node,
                secret_hash: &secret,
                user_code_hash: None,
                label: "node",
                host: "",
                requester_ip: None,
                now,
                expires_at: now + Duration::minutes(15),
            })
            .await
            .unwrap();
        let token = TokenId::new();
        let hash = format!("node-hash-{token}");
        self.store
            .consume_code(
                &secret,
                name,
                now,
                &NewToken {
                    id: token,
                    hash: &hash,
                    purpose: EnrollmentPurpose::Node,
                },
            )
            .await
            .unwrap()
            .expect("the node code redeems");
        let node = self
            .store
            .fleet_node_by_token(token)
            .await
            .unwrap()
            .expect("the node row");
        self.beat(&node, capacity, &[], None).await;
        node
    }

    async fn beat(
        &self,
        node: &FleetNode,
        capacity: u32,
        active: &[(FleetRunId, i64)],
        drain: Option<bool>,
    ) -> axle::store::HeartbeatOutcome {
        self.beat_labelled(node, capacity, active, drain, &[]).await
    }

    async fn beat_labelled(
        &self,
        node: &FleetNode,
        capacity: u32,
        active: &[(FleetRunId, i64)],
        drain: Option<bool>,
        labels: &[&str],
    ) -> axle::store::HeartbeatOutcome {
        self.store
            .fleet_heartbeat(
                node.id,
                &HeartbeatReport {
                    harnesses: ["claude-code", "codex"]
                        .map(|h| HarnessOffer {
                            name: h.into(),
                            version: "9.9.9".into(),
                            login: "ok".into(),
                            account_ref: None,
                        })
                        .to_vec(),
                    capacity,
                    labels: labels.iter().map(|l| l.to_string()).collect(),
                    active: active.to_vec(),
                    version: "0.3.0".into(),
                    os: "macos".into(),
                    arch: "aarch64".into(),
                    permission_profile: "sandboxed".into(),
                    drain,
                    now: self.now(),
                },
            )
            .await
            .unwrap()
            .expect("a live node")
    }

    async fn queue(&self, task: &Task, harness: &str, retries: u32) -> FleetRun {
        self.store
            .fleet_queue_run(&self.new_run(task, harness, retries))
            .await
            .unwrap()
            .expect("queued")
    }

    fn new_run(&self, task: &Task, harness: &str, retries: u32) -> NewRun {
        NewRun {
            id: FleetRunId::new(),
            task: task.id,
            harness: harness.into(),
            purpose: RunPurpose::Work,
            requested_by: "human".into(),
            reason: "manual".into(),
            max_runtime_minutes: 10,
            max_retries: retries,
            require_node: None,
            require_labels: Vec::new(),
            now: self.now(),
            max_live: None,
            unreserved_only: false,
        }
    }

    /// Claims for `node` offering `harnesses`; the run and its run token's id.
    async fn claim_with(
        &self,
        node: &FleetNode,
        harnesses: &[&str],
    ) -> Option<(FleetRun, TokenId)> {
        let token = TokenId::new();
        let run = self
            .store
            .fleet_claim(
                node.id,
                &ClaimOffer {
                    harnesses: harnesses.iter().map(|h| h.to_string()).collect(),
                    token_id: token,
                    token_hash: format!("run-hash-{token}"),
                    now: self.now(),
                    max_running: None,
                    held_autonomy: Vec::new(),
                },
            )
            .await
            .unwrap()?;
        Some((run, token))
    }

    async fn claim(&self, node: &FleetNode) -> Option<(FleetRun, TokenId)> {
        self.claim_with(node, &["claude-code", "codex"]).await
    }

    async fn run(&self, id: FleetRunId) -> FleetRun {
        self.store.fleet_run(id).await.unwrap().unwrap()
    }

    fn finish(&self, exit_code: i32) -> RunFinish {
        RunFinish {
            exit_code,
            summary: Some("done".into()),
            branch: Some("axl-1".into()),
            head_sha: None,
            error: None,
            log_tail: Some(format!("{}last line", "x".repeat(20_000))),
            auth_failed: false,
            now: self.now(),
        }
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

store_matrix!(
    queue_refuses_and_keeps_one_live_run_per_task,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        let first = env.queue(&task, "claude-code", 1).await;
        assert_eq!(first.status, RunStatus::Queued);
        assert_eq!(first.project_id, task.project_id);
        let again = env
            .store
            .fleet_queue_run(&env.new_run(&task, "claude-code", 1))
            .await
            .unwrap();
        assert_eq!(again, Err(QueueRefusal::AlreadyLive(first.id)));

        // A task an agent holds (its lease running) is not eligible.
        let held = env.task(&creator, None).await;
        assert!(matches!(
            env.svc.claim(&creator, held.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let refused = env
            .store
            .fleet_queue_run(&env.new_run(&held, "claude-code", 1))
            .await
            .unwrap();
        assert_eq!(refused, Err(QueueRefusal::NotEligible(TaskStatus::Claimed)));

        // Two queues of one task at once: exactly one wins.
        let racing = env.task(&creator, None).await;
        let (ra, rb) = (
            env.new_run(&racing, "claude-code", 1),
            env.new_run(&racing, "codex", 1),
        );
        let (a, b) = tokio::join!(
            env.store.fleet_queue_run(&ra),
            env.store.fleet_queue_run(&rb)
        );
        assert_eq!(
            [a.unwrap().is_ok(), b.unwrap().is_ok()]
                .iter()
                .filter(|ok| **ok)
                .count(),
            1
        );
        let mut missing = env.new_run(&racing, "codex", 1);
        missing.task = axle::domain::TaskId::new();
        assert_eq!(
            env.store.fleet_queue_run(&missing).await.unwrap(),
            Err(QueueRefusal::NoTask)
        );
    }
);

store_matrix!(
    operator_fleet_queue_completes_its_dispatch_atomically,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        let token = TokenId::new();
        let request_id = uuid::Uuid::now_v7();
        env.store
            .insert_operator_task_dispatch(&axle::store::OperatorTaskDispatch {
                token,
                request_id,
                task: task.id,
                payload: r#"{"type":"fleet","harness":"codex"}"#.into(),
                completed: false,
                created_at: env.now(),
            })
            .await
            .unwrap();

        let run = env
            .store
            .fleet_queue_operator_run(&env.new_run(&task, "codex", 1), token, request_id)
            .await
            .unwrap()
            .expect("queued");
        assert_eq!(run.task_id, task.id);
        assert!(
            env.store
                .operator_task_dispatch(token, request_id)
                .await
                .unwrap()
                .unwrap()
                .completed
        );
    }
);

store_matrix!(
    claim_takes_priority_then_age_within_capacity,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let older = env.task(&creator, None).await;
        let urgent = env.task(&creator, Some(Priority::High)).await;
        let newer = env.task(&creator, None).await;
        env.queue(&older, "claude-code", 1).await;
        env.clock.advance(Duration::seconds(1));
        env.queue(&newer, "claude-code", 1).await;
        env.queue(&urgent, "claude-code", 1).await;
        let node = env.node("macmini", 2).await;

        let (first, token) = env.claim(&node).await.expect("a run");
        assert_eq!(first.task_id, urgent.id);
        assert_eq!(first.status, RunStatus::Claimed);
        assert_eq!(first.slot, Some(1));
        assert_eq!(first.lease_epoch, 1);
        assert_eq!(first.node_name.as_deref(), Some("macmini"));
        assert_eq!(first.run_token_id, Some(token));
        assert_eq!(first.deadline_at, Some(env.now() + Duration::minutes(10)));
        // The run token acts in this scope as a `run` token until its deadline and grace.
        let kind = env
            .store
            .check_token_scopes(&format!("run-hash-{token}"), env.now())
            .await
            .unwrap()
            .expect("a live run token")
            .kind;
        assert_eq!(kind, TokenKind::Run);
        let late = env.now() + Duration::minutes(26);
        assert!(
            env.store
                .check_token_scopes(&format!("run-hash-{token}"), late)
                .await
                .unwrap()
                .is_none(),
            "the run token expires"
        );

        let (second, _) = env.claim(&node).await.expect("a second run");
        assert_eq!(second.task_id, older.id);
        assert_eq!(second.slot, Some(2));
        assert!(env.claim(&node).await.is_none(), "the node is full");
    }
);

store_matrix!(
    claim_filters_harness_and_skips_draining_nodes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        env.queue(&task, "codex", 1).await;
        let node = env.node("macmini", 1).await;
        assert!(env.claim_with(&node, &["claude-code"]).await.is_none());
        let out = env.beat(&node, 1, &[], Some(true)).await;
        assert!(out.drain);
        assert!(
            env.claim(&node).await.is_none(),
            "a draining node claims nothing"
        );
        assert!(!env.beat(&node, 1, &[], Some(false)).await.drain);
        assert!(env.claim(&node).await.is_some());
        // A removed node claims nothing and its heartbeat is refused.
        assert!(
            env.store
                .fleet_set_node_status(node.id, NodeStatus::Removed, env.now())
                .await
                .unwrap()
        );
        let other = env.task(&creator, None).await;
        env.queue(&other, "codex", 1).await;
        assert!(env.claim(&node).await.is_none());
    }
);

store_matrix!(heartbeat_renews_leases_only_at_the_epoch, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.agent("mac").await;
    let task = env.task(&creator, None).await;
    env.queue(&task, "claude-code", 1).await;
    let node = env.node("macmini", 1).await;
    let (run, _) = env.claim(&node).await.unwrap();
    env.clock.advance(Duration::seconds(60));
    let wrong = env
        .beat(&node, 1, &[(run.id, run.lease_epoch + 1)], None)
        .await;
    assert_eq!(wrong.cancel, vec![run.id]);
    let right = env.beat(&node, 1, &[(run.id, run.lease_epoch)], None).await;
    assert!(right.cancel.is_empty());
    assert_eq!(
        env.run(run.id).await.lease_expires_at,
        Some(env.now() + axle::store::RUN_LEASE)
    );
});

store_matrix!(
    expiry_loses_runs_and_retries_in_the_same_pass,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        env.queue(&task, "claude-code", 5).await;
        let node = env.node("macmini", 1).await;
        let (run, token) = env.claim(&node).await.unwrap();
        assert!(env.store.fleet_expire(env.now()).await.unwrap().is_empty());
        env.clock.advance(Duration::minutes(3));
        let expired = env.store.fleet_expire(env.now()).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].run.status, RunStatus::Lost);
        let retry = expired[0].retry.clone().expect("a retry");
        assert_eq!(retry.attempt, 2);
        assert_eq!(retry.retry_of, Some(run.id));
        assert_eq!(retry.status, RunStatus::Queued);
        assert!(
            env.store
                .check_token(&format!("run-hash-{token}"), env.now())
                .await
                .unwrap()
                .is_none(),
            "a lost run's token is revoked"
        );
        // A second pass changes nothing.
        assert!(env.store.fleet_expire(env.now()).await.unwrap().is_empty());
        // The second reclaim is allowed, but the chain parks after three lost attempts
        // even when the project's configured retry count is higher.
        let (second, _) = env.claim(&node).await.unwrap();
        assert_eq!(second.id, retry.id);
        env.clock.advance(Duration::minutes(3));
        let expired = env.store.fleet_expire(env.now()).await.unwrap();
        assert_eq!(expired.len(), 1);
        let third = expired[0].retry.clone().expect("third attempt");
        assert_eq!(third.attempt, 3);
        assert_eq!(third.retry_of, Some(second.id));
        let (third, _) = env.claim(&node).await.unwrap();
        assert_eq!(third.id, expired[0].retry.as_ref().unwrap().id);
        env.clock.advance(Duration::minutes(3));
        let expired = env.store.fleet_expire(env.now()).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert!(expired[0].retry.is_none());
    }
);

store_matrix!(overdue_runs_time_out_without_retry, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.agent("mac").await;
    let task = env.task(&creator, None).await;
    env.queue(&task, "claude-code", 3).await;
    let node = env.node("macmini", 1).await;
    let (run, _) = env.claim(&node).await.unwrap();
    for _ in 0..11 {
        env.clock.advance(Duration::minutes(1));
        env.beat(&node, 1, &[(run.id, run.lease_epoch)], None).await;
    }
    let expired = env.store.fleet_expire(env.now()).await.unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].run.status, RunStatus::TimedOut);
    assert!(expired[0].retry.is_none());
});

store_matrix!(
    phase_log_and_finish_are_guarded_on_the_epoch,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        env.queue(&task, "claude-code", 1).await;
        let node = env.node("macmini", 1).await;
        let (run, token) = env.claim(&node).await.unwrap();
        let e = run.lease_epoch;
        assert!(
            !env.store
                .fleet_phase(run.id, e + 1, None, env.now())
                .await
                .unwrap()
        );
        assert!(
            env.store
                .fleet_phase(run.id, e, Some("cloning"), env.now())
                .await
                .unwrap()
        );
        assert_eq!(env.run(run.id).await.status, RunStatus::Preparing);

        let chunks = [("hello", 1), ("world!", 2), ("again", 3)].map(|(t, seq)| LogChunk {
            seq,
            stream: "stdout".into(),
            text: t.into(),
        });
        assert!(
            env.store
                .fleet_append_log(run.id, e + 1, &chunks, 10, env.now())
                .await
                .unwrap()
                .is_none()
        );
        let appended = env
            .store
            .fleet_append_log(run.id, e, &chunks, 10, env.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((appended.accepted, appended.capped), (1, true));
        let again = env
            .store
            .fleet_append_log(run.id, e, &chunks[1..], 10, env.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((again.accepted, again.capped), (0, true));
        let lines = env.store.fleet_run_logs(run.id, 0, 10).await.unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "hello");
        let events = env.store.fleet_run_events(run.id).await.unwrap();
        assert_eq!(
            events.iter().filter(|ev| ev.kind == "log_capped").count(),
            1
        );

        assert!(
            env.store
                .fleet_finish(run.id, e + 1, &env.finish(0))
                .await
                .unwrap()
                .is_none()
        );
        let ended = env
            .store
            .fleet_finish(run.id, e, &env.finish(0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ended.status, RunStatus::Finished);
        // The tail is kept, cut to its last 16 KiB, though the log itself was capped.
        let tail = env.run(run.id).await.log_tail.unwrap();
        assert_eq!(tail.len(), axle::store::LOG_TAIL_MAX);
        assert!(tail.ends_with("last line"));
        assert!(
            env.store
                .fleet_finish(run.id, e, &env.finish(0))
                .await
                .unwrap()
                .is_none(),
            "a run ends once"
        );
        assert!(
            env.store
                .check_token(&format!("run-hash-{token}"), env.now())
                .await
                .unwrap()
                .is_none()
        );
        let kinds: Vec<String> = env
            .store
            .fleet_run_events(run.id)
            .await
            .unwrap()
            .into_iter()
            .map(|ev| ev.kind)
            .collect();
        assert_eq!(
            kinds,
            ["queued", "claimed", "preparing", "log_capped", "finished"]
        );
        // Logs age out.
        env.clock.advance(Duration::days(1));
        assert_eq!(env.store.fleet_prune_logs(env.now(), 100).await.unwrap(), 1);
        assert!(
            env.store
                .fleet_run_logs(run.id, 0, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(auth_failure_marks_the_harness_signed_out, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.agent("mac").await;
    let task = env.task(&creator, None).await;
    env.queue(&task, "codex", 5).await;
    let node = env.node("macmini", 1).await;
    let (run, _) = env.claim(&node).await.unwrap();
    let mut f = env.finish(1);
    f.auth_failed = true;
    let ended = env
        .store
        .fleet_finish(run.id, run.lease_epoch, &f)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.status, RunStatus::Failed);
    assert_eq!(ended.error.as_deref(), Some("harness login expired"));
    assert!(env.store.fleet_expire(env.now()).await.unwrap().is_empty());
    let node = env
        .store
        .fleet_node_by_token(node.token_id)
        .await
        .unwrap()
        .unwrap();
    let codex = node.harnesses.iter().find(|h| h.name == "codex").unwrap();
    assert_eq!(codex.login, "needs_login");
    let claude = node
        .harnesses
        .iter()
        .find(|h| h.name == "claude-code")
        .unwrap();
    assert_eq!(claude.login, "ok");
});

store_matrix!(
    the_first_session_of_a_run_token_binds_the_run,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        env.queue(&task, "claude-code", 1).await;
        let node = env.node("macmini", 1).await;
        let (run, token) = env.claim(&node).await.unwrap();
        let harness = env.session("macmini.f1", token).await;
        let bound = env.run(run.id).await;
        assert_eq!(bound.status, RunStatus::Running);
        assert_eq!(bound.session_id, Some(harness.session.id));
        assert_eq!(bound.started_at, Some(env.now()));
        // A second session with the same token does not take the run over.
        env.session("macmini.f1", token).await;
        assert_eq!(env.run(run.id).await.session_id, Some(harness.session.id));
        // An agent's session binds nothing.
        let other = env.agent("laptop").await;
        assert_ne!(env.run(run.id).await.session_id, Some(other.session.id));
    }
);

store_matrix!(
    a_live_run_reserves_its_task,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        let queued = env.queue(&task, "claude-code", 1).await;
        let agent = env.agent("laptop").await;
        let err = env.svc.claim(&agent, task.id).await.unwrap_err();
        assert!(matches!(err, TaskError::ReservedByFleet { .. }), "{err:?}");
        assert!(err.to_string().starts_with(&format!(
            "reserved for fleet run {}",
            axle::store::run_short(queued.id)
        )));
        let claimable = env
            .svc
            .claimable(&agent, project_of(&agent), 10)
            .await
            .unwrap();
        assert!(claimable.tasks.iter().all(|t| t.id != task.id));
        assert!(
            env.svc
                .claim_next(&agent, project_of(&agent))
                .await
                .unwrap()
                .is_none()
        );

        // The run's own harness claims it.
        let node = env.node("macmini", 1).await;
        let (run, token) = env.claim(&node).await.unwrap();
        let harness = env.session("macmini.f1", token).await;
        let claimed = env.svc.claim(&harness, task.id).await.unwrap();
        assert!(matches!(claimed, ClaimOutcome::Claimed(_)), "{claimed:?}");

        // It ended holding the task: a follow-up run takes it over where it stands.
        env.store
            .fleet_finish(run.id, run.lease_epoch, &env.finish(0))
            .await
            .unwrap()
            .unwrap();
        let mut followup = env.new_run(&task, "claude-code", 1);
        followup.purpose = RunPurpose::Followup;
        env.store.fleet_queue_run(&followup).await.unwrap().unwrap();
        let (_, token2) = env.claim(&node).await.unwrap();
        let harness2 = env.session("macmini.f1", token2).await;
        match env.svc.claim(&harness2, task.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => {
                assert_eq!(t.status, TaskStatus::Claimed);
                assert_eq!(t.owner_session_id, Some(harness2.session.id));
            }
            other => panic!("expected the takeover, got {other:?}"),
        }
    }
);

store_matrix!(the_human_closing_a_task_cancels_its_run, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.agent("mac").await;
    let task = env.task(&creator, None).await;
    let run = env.queue(&task, "claude-code", 1).await;
    env.svc.cancel(Caller::Human, task.id).await.unwrap();
    let after = env.run(run.id).await;
    assert_eq!(after.status, RunStatus::Cancelled);
    assert!(
        env.store
            .fleet_runs(&RunFilter {
                task: Some(task.id),
                live_only: true,
                unsettled: false,
                ended_only: false,
                limit: 10,
            })
            .await
            .unwrap()
            .is_empty()
    );
    // The creating agent's own cancel is not the human's: it leaves runs to the scheduler.
    let other = env.task(&creator, None).await;
    let run = env.queue(&other, "claude-code", 1).await;
    env.svc
        .cancel(Caller::Agent(&creator), other.id)
        .await
        .unwrap();
    assert_eq!(env.run(run.id).await.status, RunStatus::Queued);
});

store_matrix!(
    run_github_tokens_are_listed_for_revocation_once_ended,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        env.queue(&task, "claude-code", 1).await;
        let node = env.node("macmini", 1).await;
        let (run, _) = env.claim(&node).await.unwrap();
        let row = RunGithubToken {
            id: uuid::Uuid::now_v7(),
            run_id: run.id,
            sealed: "sealed".into(),
            key_id: "k1".into(),
            expires_at: env.now() + Duration::hours(1),
        };
        let mut stale = row.clone();
        stale.id = uuid::Uuid::now_v7();
        assert!(
            !env.store
                .fleet_put_github_token(&stale, run.lease_epoch + 1, env.now())
                .await
                .unwrap(),
            "not for another epoch"
        );
        assert!(
            env.store
                .fleet_put_github_token(&row, run.lease_epoch, env.now())
                .await
                .unwrap()
        );
        assert_eq!(
            env.store
                .fleet_github_token(run.id, env.now() + Duration::minutes(5))
                .await
                .unwrap(),
            Some(row.clone())
        );
        assert!(
            env.store
                .fleet_github_token(run.id, env.now() + Duration::hours(2))
                .await
                .unwrap()
                .is_none(),
            "too close to expiry"
        );
        assert!(
            env.store
                .fleet_github_tokens_to_revoke(env.now())
                .await
                .unwrap()
                .is_empty()
        );
        env.store
            .fleet_cancel(run.id, "human", env.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            env.store
                .fleet_github_tokens_to_revoke(env.now())
                .await
                .unwrap(),
            vec![row.clone()]
        );
        stale.id = uuid::Uuid::now_v7();
        assert!(
            !env.store
                .fleet_put_github_token(&stale, run.lease_epoch, env.now())
                .await
                .unwrap(),
            "not once the run ended"
        );
        env.store
            .fleet_mark_github_token_revoked(row.id, env.now())
            .await
            .unwrap();
        assert!(
            env.store
                .fleet_github_tokens_to_revoke(env.now())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            env.store
                .fleet_github_token(run.id, env.now())
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(node_enrollment_mints_a_node_token_and_row, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let node = env.node("macmini", 1).await;
    assert_eq!(node.name, "macmini");
    assert_eq!(node.status, NodeStatus::Active);
    let kind = env
        .store
        .check_token_scopes(&format!("node-hash-{}", node.token_id), env.now())
        .await
        .unwrap()
        .unwrap()
        .kind;
    assert_eq!(kind, TokenKind::Node);
    // The Tokens page and the machine listings never show node tokens.
    assert!(
        env.store
            .list_tokens()
            .await
            .unwrap()
            .iter()
            .all(|t| t.id != node.token_id)
    );
    assert!(
        !env.store
            .listed_token_scopes()
            .await
            .unwrap()
            .contains_key(&node.token_id)
    );
    // A node code is not redeemed as an agent's.
    let now = env.now();
    env.store
        .insert_enrollment(&NewEnrollment {
            id: EnrollmentId::new(),
            kind: EnrollmentKind::Code,
            purpose: EnrollmentPurpose::Node,
            secret_hash: "s2",
            user_code_hash: None,
            label: "n",
            host: "",
            requester_ip: None,
            now,
            expires_at: now + Duration::minutes(15),
        })
        .await
        .unwrap();
    let as_agent = env
        .store
        .consume_code(
            "s2",
            "laptop",
            now,
            &NewToken {
                id: TokenId::new(),
                hash: "h2",
                purpose: EnrollmentPurpose::Agent,
            },
        )
        .await
        .unwrap();
    assert!(as_agent.is_none());
    // The same machine enrolling again replaces its node and revokes the old token.
    let again = env.node("macmini", 1).await;
    assert_ne!(again.id, node.id);
    let nodes = env.store.fleet_nodes().await.unwrap();
    let old = nodes.iter().find(|n| n.id == node.id).unwrap();
    assert_eq!(old.status, NodeStatus::Removed);
    assert!(
        env.store
            .check_token(&format!("node-hash-{}", node.token_id), env.now())
            .await
            .unwrap()
            .is_none(),
        "the replaced node's token is revoked"
    );
});

store_matrix!(
    a_follow_up_keeps_what_a_blocked_task_waits_on,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let blocker = env.task(&creator, None).await;
        let task = env.task(&creator, None).await;
        env.queue(&task, "claude-code", 1).await;
        let node = env.node("macmini", 1).await;
        let (first, token) = env.claim(&node).await.unwrap();
        let harness = env.session("macmini.f1", token).await;
        assert!(matches!(
            env.svc.claim(&harness, task.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        env.svc
            .block_with(
                &harness,
                task.id,
                BlockInput {
                    ask: None,
                    options: None,
                    reason: Some("needs the api".into()),
                    waiting_on: Some(WaitingOn::Task(blocker.id)),
                    unblock: None,
                    until: None,
                },
            )
            .await
            .unwrap();
        env.store
            .fleet_finish(first.id, first.lease_epoch, &env.finish(0))
            .await
            .unwrap()
            .unwrap();

        // A follow-up run takes the blocked task over: still blocked, on the same task.
        let mut followup = env.new_run(&task, "claude-code", 1);
        followup.purpose = RunPurpose::Followup;
        env.store.fleet_queue_run(&followup).await.unwrap().unwrap();
        let (_, token2) = env.claim(&node).await.unwrap();
        let harness2 = env.session("macmini.f1", token2).await;
        let taken = match env.svc.claim(&harness2, task.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected the takeover, got {other:?}"),
        };
        assert_eq!(taken.status, TaskStatus::Blocked);
        assert_eq!(taken.owner_session_id, Some(harness2.session.id));
        assert!(taken.block.is_some(), "the block survives the takeover");

        // The blocker finishing unblocks it for the follow-up's session.
        env.svc
            .mark_done_by_human(blocker.id, None, DoneScope::Only)
            .await
            .unwrap();
        let after = env.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(after.status, TaskStatus::Claimed);
        assert_eq!(after.block, None);
        assert_eq!(after.owner_session_id, Some(harness2.session.id));
    }
);

store_matrix!(
    a_lapsed_lease_is_not_renewed,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        env.queue(&task, "claude-code", 1).await;
        let node = env.node("macmini", 1).await;
        let (run, _) = env.claim(&node).await.unwrap();
        // The node wakes after its lease lapsed, before the scheduler marked the run lost.
        env.clock.advance(Duration::minutes(3));
        let out = env.beat(&node, 1, &[(run.id, run.lease_epoch)], None).await;
        assert_eq!(out.cancel, vec![run.id]);
        let expired = env.store.fleet_expire(env.now()).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].run.status, RunStatus::Lost);
    }
);

store_matrix!(ended_runs_list_the_latest_ended_first, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.agent("mac").await;
    let older = env.task(&creator, None).await;
    let newer = env.task(&creator, None).await;
    let waiting = env.task(&creator, None).await;
    let a = env.queue(&older, "claude-code", 1).await;
    env.clock.advance(Duration::minutes(1));
    let b = env.queue(&newer, "claude-code", 1).await;
    env.clock.advance(Duration::minutes(1));
    env.queue(&waiting, "claude-code", 1).await;
    env.clock.advance(Duration::minutes(1));
    env.store
        .fleet_cancel(b.id, "human", env.now())
        .await
        .unwrap()
        .unwrap();
    env.clock.advance(Duration::minutes(1));
    env.store
        .fleet_cancel(a.id, "human", env.now())
        .await
        .unwrap()
        .unwrap();
    let ended: Vec<_> = env
        .store
        .fleet_runs(&RunFilter {
            ended_only: true,
            limit: 10,
            ..RunFilter::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ended, [a.id, b.id], "the run queued first ended last");
});

store_matrix!(log_tail_skips_stdout_and_short_ids_resolve, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.agent("mac").await;
    let task = env.task(&creator, None).await;
    env.queue(&task, "claude-code", 1).await;
    let node = env.node("macmini", 1).await;
    let (run, _) = env.claim(&node).await.unwrap();
    let chunks = [
        ("node", "cloning"),
        ("stdout", "{\"type\":\"assistant\"}"),
        ("stderr", "warn one"),
        ("stdout", "{\"type\":\"result\"}"),
        ("stderr", "warn two"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (stream, text))| LogChunk {
        seq: i as i64 + 1,
        stream: (*stream).into(),
        text: (*text).into(),
    })
    .collect::<Vec<_>>();
    env.store
        .fleet_append_log(run.id, run.lease_epoch, &chunks, 1 << 20, env.now())
        .await
        .unwrap()
        .unwrap();
    let tail: Vec<String> = env
        .store
        .fleet_run_log_tail(run.id, 2)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.text)
        .collect();
    assert_eq!(
        tail,
        ["warn one", "warn two"],
        "the newest non-stdout lines, in order"
    );
    assert_eq!(
        env.store
            .fleet_run_log_tail(run.id, 10)
            .await
            .unwrap()
            .len(),
        3
    );

    let short = axle::store::run_short(run.id);
    assert_eq!(
        env.store.fleet_run_by_short(&short).await.unwrap(),
        Some(run.id)
    );
    assert_eq!(
        env.store
            .fleet_run_by_short(&short.to_uppercase())
            .await
            .unwrap(),
        Some(run.id)
    );
    assert_eq!(
        env.store.fleet_run_by_short("run-00000000").await.unwrap(),
        None
    );
    assert_eq!(
        env.store.fleet_run_by_short("axl-12345678").await.unwrap(),
        None
    );
});

store_matrix!(
    a_run_goes_only_to_a_node_its_selector_matches,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.agent("mac").await;
        let task = env.task(&creator, None).await;
        let plain = env.node("macmini", 1).await;
        env.beat_labelled(&plain, 1, &[], None, &["arm64"]).await;
        let boxed = env.node("buildbox", 1).await;
        env.beat_labelled(&boxed, 1, &[], None, &["arm64", "executor:docker"])
            .await;
        let mut wanted = env.new_run(&task, "claude-code", 1);
        wanted.require_labels = vec!["executor:docker".into()];
        let queued = env
            .store
            .fleet_queue_run(&wanted)
            .await
            .unwrap()
            .expect("queued");
        assert_eq!(queued.require_labels, vec!["executor:docker".to_string()]);
        assert_eq!(queued.require_node, None);

        assert!(
            env.claim(&plain).await.is_none(),
            "a node without the label never gets the run"
        );
        let (run, _) = env
            .claim(&boxed)
            .await
            .expect("the matching node claims it");
        assert_eq!(run.id, queued.id);

        // The node goes quiet: the retry keeps the selector, so only the matching node takes it.
        env.clock.advance(Duration::minutes(3));
        let expired = env.store.fleet_expire(env.now()).await.unwrap();
        let retry = expired[0].retry.clone().expect("a retry");
        assert_eq!(retry.require_labels, vec!["executor:docker".to_string()]);
        env.beat_labelled(&plain, 1, &[], None, &["arm64"]).await;
        env.beat_labelled(&boxed, 1, &[], None, &["arm64", "executor:docker"])
            .await;
        assert!(env.claim(&plain).await.is_none());
        let (again, _) = env.claim(&boxed).await.expect("the retry");
        assert_eq!(again.id, retry.id);

        // A run naming a node goes to that node only, labels or not.
        let named = env.task(&creator, None).await;
        let mut on_mini = env.new_run(&named, "claude-code", 0);
        on_mini.require_node = Some("macmini".into());
        on_mini.require_labels = vec!["arm64".into()];
        env.store.fleet_queue_run(&on_mini).await.unwrap().unwrap();
        let other = env.node("spare", 1).await;
        env.beat_labelled(&other, 1, &[], None, &["arm64"]).await;
        assert!(
            env.claim(&other).await.is_none(),
            "another name never gets it"
        );
        let (mine, _) = env.claim(&plain).await.expect("the named node claims it");
        assert_eq!(mine.require_node.as_deref(), Some("macmini"));
    }
);

// Fleets 5/7: autonomy's queue stops at the `FleetPolicy` limit in the guarded insert; the
// human's Run on fleet (no `max_live`) still queues and waits.
store_matrix!(
    autonomy_queue_stops_at_the_policy_limit,
    |store| async move {
        let env = Env::new(store);
        let a = env.agent("mbp").await;
        let mut tasks = Vec::new();
        for _ in 0..4 {
            tasks.push(env.task(&a, None).await);
        }
        let auto = |task: &Task| NewRun {
            max_live: Some(2),
            unreserved_only: true,
            reason: "autonomy".into(),
            ..env.new_run(task, "claude-code", 0)
        };
        for t in &tasks[..2] {
            env.store
                .fleet_queue_run(&auto(t))
                .await
                .unwrap()
                .expect("under the limit");
        }
        assert_eq!(
            env.store.fleet_queue_run(&auto(&tasks[2])).await.unwrap(),
            Err(QueueRefusal::Limit(2)),
            "the third live run in the scope is refused"
        );
        let manual = env.queue(&tasks[2], "claude-code", 0).await;
        assert_eq!(
            manual.status,
            RunStatus::Queued,
            "a manual run is not limited at queue"
        );
        assert_eq!(
            env.store.fleet_queue_run(&auto(&tasks[3])).await.unwrap(),
            Err(QueueRefusal::Limit(2))
        );
    }
);

// The claim admits a run only while the scope holds fewer than `max_running` runs.
store_matrix!(claim_stops_at_the_running_limit, |store| async move {
    let env = Env::new(store);
    let a = env.agent("mbp").await;
    let node = env.node("macmini", 4).await;
    for _ in 0..2 {
        let t = env.task(&a, None).await;
        env.queue(&t, "claude-code", 0).await;
    }
    let claim = |max: Option<u32>| {
        let token = TokenId::new();
        let store = env.store.clone();
        let node = node.id;
        let now = env.now();
        async move {
            store
                .fleet_claim(
                    node,
                    &ClaimOffer {
                        harnesses: vec!["claude-code".into()],
                        token_id: token,
                        token_hash: format!("run-hash-{token}"),
                        now,
                        max_running: max,
                        held_autonomy: Vec::new(),
                    },
                )
                .await
                .unwrap()
        }
    };
    assert!(claim(Some(1)).await.is_some(), "the first run is admitted");
    assert!(
        claim(Some(1)).await.is_none(),
        "the second waits queued at a limit of one running"
    );
    assert!(claim(None).await.is_some(), "no limit admits it");
});

// Autonomy never queues a run for a task a session is reserved for (a wake about to claim it).
store_matrix!(autonomy_queue_skips_a_reserved_task, |store| async move {
    let env = Env::new(store);
    let a = env.agent("mbp").await;
    let t = env.task(&a, None).await;
    let now = env.now();
    env.store
        .report_turn(
            a.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - Duration::minutes(30),
        )
        .await
        .unwrap();
    env.store.touch_heartbeat(a.session.id, now).await.unwrap();
    assert!(
        env.store
            .reserve_session(&axle::store::Reservation {
                session: a.session.id,
                task: Some(t.id),
                now,
                until: now + Duration::minutes(10),
                live_since: now - Duration::hours(1),
                idle_before: now + Duration::seconds(1),
                new_job: true,
                claim_cap: 1,
                allow_unsanctioned: true,
            })
            .await
            .unwrap(),
        "the session is reserved for the task"
    );
    let auto = NewRun {
        unreserved_only: true,
        ..env.new_run(&t, "claude-code", 0)
    };
    assert_eq!(
        env.store.fleet_queue_run(&auto).await.unwrap(),
        Err(QueueRefusal::NotEligible(TaskStatus::Open))
    );
    env.queue(&t, "claude-code", 0).await;
});

// A live run refuses a session's reservation for its task (the fan-out and the wake queue
// skip it), so a session and a run never both take it.
store_matrix!(
    a_live_run_refuses_a_session_reservation,
    |store| async move {
        let env = Env::new(store);
        let a = env.agent("mbp").await;
        let t = env.task(&a, None).await;
        let now = env.now();
        env.store
            .report_turn(
                a.session.id,
                Some(axle::domain::TurnState::Idle),
                Some(axle::domain::WakeChannel::ClaudeSocket),
                now - Duration::minutes(30),
            )
            .await
            .unwrap();
        env.store.touch_heartbeat(a.session.id, now).await.unwrap();
        env.queue(&t, "claude-code", 0).await;
        assert!(
            !env.store
                .reserve_session(&axle::store::Reservation {
                    session: a.session.id,
                    task: Some(t.id),
                    now,
                    until: now + Duration::minutes(10),
                    live_since: now - Duration::hours(1),
                    idle_before: now + Duration::seconds(1),
                    new_job: true,
                    claim_cap: 1,
                    allow_unsanctioned: true,
                })
                .await
                .unwrap(),
            "no reservation for a task a run holds"
        );
    }
);

// A node whose account is at autonomy's limit for a harness takes no autonomous run on it; a
// human's run still goes.
store_matrix!(a_held_harness_skips_autonomous_runs, |store| async move {
    let env = Env::new(store);
    let a = env.agent("mbp").await;
    let node = env.node("macmini", 4).await;
    let auto_task = env.task(&a, None).await;
    let auto = env
        .store
        .fleet_queue_run(&NewRun {
            reason: "autonomy".into(),
            ..env.new_run(&auto_task, "claude-code", 0)
        })
        .await
        .unwrap()
        .expect("queued");
    let claim = |held: Vec<String>| {
        let token = TokenId::new();
        let store = env.store.clone();
        let node = node.id;
        let now = env.now();
        async move {
            store
                .fleet_claim(
                    node,
                    &ClaimOffer {
                        harnesses: vec!["claude-code".into()],
                        token_id: token,
                        token_hash: format!("run-hash-{token}"),
                        now,
                        max_running: None,
                        held_autonomy: held,
                    },
                )
                .await
                .unwrap()
        }
    };
    assert!(claim(vec!["claude-code".into()]).await.is_none());
    let manual_task = env.task(&a, None).await;
    let manual = env.queue(&manual_task, "claude-code", 0).await;
    assert_eq!(
        claim(vec!["claude-code".into()]).await.map(|r| r.id),
        Some(manual.id),
        "the human's run goes"
    );
    assert_eq!(
        claim(Vec::new()).await.map(|r| r.id),
        Some(auto.id),
        "not held: the autonomous run goes"
    );
});
