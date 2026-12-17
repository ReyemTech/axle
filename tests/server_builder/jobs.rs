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
