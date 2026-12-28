//! The supervisor: cadence, cancel, restart after a panic, abort after `JOB_DRAIN`, children.

use super::*;
use axle::embed::JOB_DRAIN;

#[tokio::test]
async fn every_job_runs_at_start_then_each_period_and_stops_on_shutdown() {
    let (job, runs) = Counting::new(Then::Return);
    let mut server = builder()
        .await
        .with_job(JobSpec::every("tick", Duration::from_millis(100), job))
        .build()
        .unwrap();
    let running = server.start().await.unwrap();
    assert!(eventually(Duration::from_secs(1), || runs.load(Ordering::SeqCst) >= 1).await);
    tokio::time::sleep(Duration::from_millis(450)).await;
    let n = runs.load(Ordering::SeqCst);
    assert!(
        (4..=8).contains(&n),
        "{n} runs in ~0.5 s at a 100 ms period"
    );
    let report = running.shutdown().await;
    assert!(
        report.stopped.contains(&"job:tick".to_string()),
        "{report:?}"
    );
    assert!(report.aborted.is_empty(), "{report:?}");
    let after = runs.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(runs.load(Ordering::SeqCst), after, "ran after shutdown");
}

#[tokio::test]
async fn loop_job_returns_on_cancel() {
    let (job, runs) = Counting::new(Then::WaitCancel);
    let mut server = builder()
        .await
        .with_job(JobSpec::looping("waiter", job).per_scope())
        .build()
        .unwrap();
    let running = server.start().await.unwrap();
    assert!(eventually(Duration::from_secs(1), || runs.load(Ordering::SeqCst) == 1).await);
    let report = running.shutdown().await;
    assert!(report.stopped.contains(&"job:waiter".to_string()));
    assert!(report.aborted.is_empty());
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "a clean return is not restarted"
    );
}

#[tokio::test]
async fn a_panicking_job_is_restarted_and_counted() {
    let (job, runs) = Counting::new(Then::PanicOnce);
    let mut server = builder()
        .await
        .with_job(JobSpec::looping("flaky", job))
        .build()
        .unwrap();
    let metrics = server.context().metrics().clone();
    let running = server.start().await.unwrap();
    // The first run panics; the restart waits the first backoff (1 s). The second run
    // returns before shutdown, which is a failure too, so it keeps restarting.
    assert!(eventually(Duration::from_secs(3), || runs.load(Ordering::SeqCst) >= 2).await);
    let text = metrics.encode();
    assert!(
        text.contains("axl_job_restarts_total{job=\"flaky\"}"),
        "{text}"
    );
    running.shutdown().await;
}

#[tokio::test]
async fn a_job_that_ignores_cancel_is_aborted_after_the_drain() {
    let (job, _runs) = Counting::new(Then::Hang);
    let mut server = builder()
        .await
        .with_job(JobSpec::looping("stubborn", job))
        .build()
        .unwrap();
    let running = server.start().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = std::time::Instant::now();
    let report = running.shutdown().await;
    let took = started.elapsed();
    assert_eq!(report.aborted, vec!["job:stubborn".to_string()]);
    assert!(took >= JOB_DRAIN, "aborted after {took:?}");
    assert!(took < JOB_DRAIN + Duration::from_secs(3), "{took:?}");
}

/// Sets its flag when dropped (a child task ending, by return or abort).
struct DropFlag(Arc<AtomicUsize>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Parent {
    child_started: Arc<AtomicUsize>,
    child_ended: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Job for Parent {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        let flag = DropFlag(self.child_ended.clone());
        let started = self.child_started.clone();
        ctx.spawn_child(async move {
            let _flag = flag;
            started.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        });
        ctx.cancel.wait().await;
        Ok(())
    }
}

#[tokio::test]
async fn children_end_with_their_parent() {
    let child_started = Arc::new(AtomicUsize::new(0));
    let child_ended = Arc::new(AtomicUsize::new(0));
    let mut server = builder()
        .await
        .with_job(JobSpec::looping(
            "parent",
            Arc::new(Parent {
                child_started: child_started.clone(),
                child_ended: child_ended.clone(),
            }),
        ))
        .build()
        .unwrap();
    let running = server.start().await.unwrap();
    assert!(
        eventually(Duration::from_secs(1), || child_started
            .load(Ordering::SeqCst)
            == 1)
        .await
    );
    assert_eq!(child_ended.load(Ordering::SeqCst), 0);
    let report = running.shutdown().await;
    assert!(report.aborted.is_empty(), "{report:?}");
    assert!(
        eventually(Duration::from_secs(1), || child_ended
            .load(Ordering::SeqCst)
            == 1)
        .await
    );
}

#[tokio::test]
async fn a_second_start_is_refused() {
    let mut server = builder().await.build().unwrap();
    let running = server.start().await.unwrap();
    assert_eq!(
        server.start().await.err(),
        Some(axle::embed::StartError::AlreadyStarted)
    );
    running.shutdown().await;
}

/// `JobSpec::on_workers`: started where background work runs (`worker`, `all`), never on a
/// `web` process; an every-replica job starts everywhere.
#[tokio::test]
async fn worker_placed_jobs_start_only_where_background_work_runs() {
    for (role, expect_worker_job) in [
        ("web", false),
        ("api", false),
        ("worker", true),
        ("all", true),
    ] {
        let (everywhere, _) = Counting::new(Then::WaitCancel);
        let (background, _) = Counting::new(Then::WaitCancel);
        let mut server = ServerBuilder::new(config_with(&[("AXL_ROLE", role)]), store().await)
            .with_job(JobSpec::looping("everywhere", everywhere))
            .with_job(JobSpec::looping("sources", background).on_workers())
            .build()
            .unwrap();
        let running = server.start().await.unwrap();
        let names: Vec<String> = running.tasks().iter().map(ToString::to_string).collect();
        assert!(
            names.contains(&"job:everywhere".to_string()),
            "{role}: {names:?}"
        );
        assert_eq!(
            names.contains(&"job:sources".to_string()),
            expect_worker_job,
            "{role}: {names:?}"
        );
        running.shutdown().await;
    }
}

/// The `lifecycle-stalls` job's pass (`service::stalls::release_pass`), run by hand on the
/// builder's scope under a test clock.
mod stalls {
    use super::super::policy::{Env, T0};
    use axle::clock::Clock;
    use axle::domain::{
        Actor, Importance, MessageKind, PrState, Task, TaskEventKind, TaskStatus, WaitingOn,
    };
    use axle::service::identity::Resolved;
    use axle::service::tasks::{BlockInput, Caller};
    use axle::settings::SettingScope;
    use axle::store::{PrSnapshot, WorkspaceWrite};

    async fn pass(env: &Env) -> usize {
        axle::service::stalls::release_pass(
            &**env.scope.store(),
            env.scope.tasks(),
            env.clock.now(),
        )
        .await
        .unwrap()
    }

    async fn blocked(env: &Env, a: &Resolved, waiting_on: Option<WaitingOn>) -> Task {
        let task = env.claimed(a).await;
        env.scope
            .tasks()
            .block_with(
                a,
                task.id,
                BlockInput {
                    ask: None,
                    options: None,
                    reason: Some("waiting".into()),
                    waiting_on,
                    ..BlockInput::default()
                },
            )
            .await
            .unwrap()
    }

    async fn task(env: &Env, t: &Task) -> Task {
        env.scope.store().get_task(t.id).await.unwrap().unwrap()
    }

    fn hours(n: i64) -> time::Duration {
        time::Duration::hours(n)
    }

    #[tokio::test]
    async fn releases_a_quiet_blocked_holder_after_the_hours_not_before() {
        let env = Env::new(None).await;
        let a = env.agent().await;
        let t = blocked(&env, &a, None).await;
        env.clock.advance(hours(23));
        assert_eq!(pass(&env).await, 0);
        assert_eq!(task(&env, &t).await.status, TaskStatus::Blocked);
        env.clock.advance(hours(1));
        assert_eq!(pass(&env).await, 1);
        let now = task(&env, &t).await;
        assert_eq!(now.status, TaskStatus::Open);
        assert_eq!(now.owner_session_id, None);
    }

    #[tokio::test]
    async fn never_releases_at_zero() {
        let env = Env::new(None).await;
        let a = env.agent().await;
        let t = blocked(&env, &a, None).await;
        env.scope
            .store()
            .put_setting(
                SettingScope::Project(t.project_id),
                "work.stall_release_hours",
                Some(&serde_json::json!(0)),
                "test",
                T0,
            )
            .await
            .unwrap();
        env.clock.advance(hours(24 * 30));
        assert_eq!(pass(&env).await, 0);
        assert_eq!(task(&env, &t).await.status, TaskStatus::Blocked);
    }

    #[tokio::test]
    async fn never_releases_a_task_waiting_on_the_human_or_a_task() {
        let env = Env::new(None).await;
        let a = env.agent().await;
        let other = env.claimed(&a).await;
        let on_human = blocked(&env, &a, Some(WaitingOn::Human)).await;
        let on_task = blocked(&env, &a, Some(WaitingOn::Task(other.id))).await;
        env.clock.advance(hours(48));
        assert_eq!(pass(&env).await, 0);
        for t in [&on_human, &on_task] {
            let now = task(&env, t).await;
            assert_eq!(now.status, TaskStatus::Blocked);
            assert_eq!(now.owner_session_id, Some(a.session.id));
        }
    }

    /// Unpushed work is never released: the human gets one high-importance note, not again
    /// while nothing happens on the task, and two workers running together write it once.
    #[tokio::test]
    async fn never_releases_unpushed_work_and_tells_the_human_once() {
        let env = Env::new(None).await;
        let a = env.agent().await;
        let t = blocked(&env, &a, None).await;
        env.scope
            .store()
            .record_workspace(&WorkspaceWrite {
                session: a.session.id,
                actor: Actor::Agent(a.agent.id, a.session.id),
                host: "mbp",
                path: "/work/axle",
                branch: Some("feat/x"),
                now: T0,
                token: None,
                explicit: Some((t.id, a.agent.id)),
            })
            .await
            .unwrap();
        env.clock.advance(hours(25));
        let (one, two) = tokio::join!(pass(&env), pass(&env));
        assert_eq!(one + two, 1, "one worker wrote");
        assert_eq!(pass(&env).await, 0, "told once");
        let now = task(&env, &t).await;
        assert_eq!(now.status, TaskStatus::Blocked);
        assert_eq!(now.owner_session_id, Some(a.session.id));
        let events = env.scope.store().task_events(t.id).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == TaskEventKind::StallEscalated)
                .count(),
            1
        );
        let notes: Vec<_> = env
            .scope
            .store()
            .task_thread(t.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .collect();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].importance, Importance::High);
        assert!(
            notes[0].body.contains("mbp at /work/axle"),
            "{}",
            notes[0].body
        );
    }

    #[tokio::test]
    async fn two_workers_release_once() {
        let env = Env::new(None).await;
        let a = env.agent().await;
        let t = blocked(&env, &a, None).await;
        env.clock.advance(hours(25));
        let (one, two) = tokio::join!(pass(&env), pass(&env));
        assert_eq!(one + two, 1);
        let events = env.scope.store().task_events(t.id).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == TaskEventKind::ForceReleased)
                .count(),
            1
        );
        let notes = env.scope.store().task_thread(t.id).await.unwrap();
        assert_eq!(
            notes
                .iter()
                .filter(|m| m.kind == MessageKind::System)
                .count(),
            1,
            "{notes:?}"
        );
    }

    #[tokio::test]
    async fn releases_a_review_task_only_when_its_pr_conflicts_or_fails_ci() {
        let env = Env::new(None).await;
        let a = env.agent().await;
        let t = env.claimed(&a).await;
        env.scope.tasks().to_review(&a, t.id, None).await.unwrap();
        env.scope
            .delivery()
            .link_pr(Caller::Agent(&a), t.id, "https://github.com/acme/a/pull/12")
            .await
            .unwrap();
        let snapshot = |mergeable: &str| PrSnapshot {
            repo: "acme/a".into(),
            number: 12,
            state: PrState::Open,
            title: "Change".into(),
            head_ref: "feat/x".into(),
            head_sha: "aa1".into(),
            base_ref: "main".into(),
            default_branch: Some("main".into()),
            merged_at: None,
            merge_commit_sha: None,
            mergeable: Some(mergeable.into()),
            opened_at: None,
        };
        let store = env.scope.store();
        store
            .update_pr_snapshot(&snapshot("clean"), env.clock.now())
            .await
            .unwrap()
            .expect("the task holds the PR");
        env.clock.advance(hours(48));
        assert_eq!(pass(&env).await, 0, "a clean PR may wait on a reviewer");
        assert_eq!(task(&env, &t).await.status, TaskStatus::Review);

        store
            .update_pr_snapshot(&snapshot("dirty"), env.clock.now())
            .await
            .unwrap();
        assert_eq!(pass(&env).await, 1);
        let now = task(&env, &t).await;
        assert_eq!(now.status, TaskStatus::Open);
        assert_eq!(now.owner_session_id, None);
    }
}

/// The stale-holder job is built in, runs only where background work does, and its name is
/// reserved.
#[tokio::test]
async fn the_stalls_job_runs_on_workers() {
    for (role, expected) in [("web", false), ("worker", true)] {
        let mut server = ServerBuilder::new(config_with(&[("AXL_ROLE", role)]), store().await)
            .build()
            .unwrap();
        let running = server.start().await.unwrap();
        let names: Vec<String> = running.tasks().iter().map(ToString::to_string).collect();
        assert_eq!(
            names.contains(&"job:lifecycle-stalls".to_string()),
            expected,
            "{role}: {names:?}"
        );
        running.shutdown().await;
    }
    let (job, _) = Counting::new(Then::Return);
    assert!(
        builder()
            .await
            .with_job(JobSpec::every(
                "lifecycle-stalls",
                Duration::from_secs(1),
                job
            ))
            .build()
            .is_err()
    );
}
