//! `build()`: validation, and no side effects.

use super::*;
use axle::embed::{Placement, Schedule};

fn every(name: &'static str, job: Arc<dyn Job>) -> JobSpec {
    JobSpec::every(name, Duration::from_millis(10), job)
}

#[tokio::test]
async fn refuses_bad_registrations_and_runs_nothing() {
    let (job, runs) = Counting::new(Then::Return);
    let cases: Vec<(ServerBuilder, BuildError)> = vec![
        (
            builder()
                .await
                .with_job(every("tick", job.clone()))
                .with_job(every("tick", job.clone())),
            BuildError::DuplicateName {
                kind: "job",
                name: "tick".into(),
            },
        ),
        (
            builder().await.with_job(every("leader", job.clone())),
            BuildError::DuplicateName {
                kind: "job",
                name: "leader".into(),
            },
        ),
        (
            builder()
                .await
                .with_job(every("both", job.clone()))
                .with_event_subscriber(SubscriberSpec::new(
                    "both",
                    Source::All,
                    Arc::new(Recorder::default()),
                )),
            BuildError::DuplicateName {
                kind: "subscriber",
                name: "both".into(),
            },
        ),
        (
            builder().await.with_event_subscriber(SubscriberSpec::new(
                "handoff",
                Source::Local,
                Arc::new(Recorder::default()),
            )),
            BuildError::DuplicateName {
                kind: "subscriber",
                name: "handoff".into(),
            },
        ),
        (
            builder().await.with_job(every("Not OK", job.clone())),
            BuildError::InvalidName {
                kind: "job",
                name: "Not OK".into(),
            },
        ),
        (
            builder().await.with_job(every("", job.clone())),
            BuildError::InvalidName {
                kind: "job",
                name: String::new(),
            },
        ),
        (
            builder().await.with_job(JobSpec {
                placement: Placement::OncePerCluster,
                ..every("cluster", job.clone())
            }),
            BuildError::PlacementNotSupported {
                job: "cluster".into(),
            },
        ),
        (
            builder().await.with_job(JobSpec {
                schedule: Schedule::Every(Duration::ZERO),
                ..every("zero", job.clone())
            }),
            BuildError::InvalidSchedule { job: "zero".into() },
        ),
    ];
    for (b, want) in cases {
        match b.build() {
            Err(got) => assert_eq!(got, want),
            Ok(_) => panic!("built despite {want}"),
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0, "a refused build ran a job");
}

#[test]
fn build_needs_a_runtime() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let b = rt.block_on(builder());
    drop(rt);
    assert_eq!(b.build().err(), Some(BuildError::NoRuntime));
}

#[tokio::test]
async fn build_starts_no_job_or_subscriber() {
    let (job, runs) = Counting::new(Then::Return);
    let recorder = Arc::new(Recorder::default());
    let server = builder()
        .await
        .with_job(every("tick", job))
        .with_event_subscriber(SubscriberSpec::new("rec", Source::All, recorder.clone()))
        .build()
        .unwrap();
    // A router serves without starting background work.
    let _router = server.router();
    let scope = server.context().scopes()[0].clone();
    scope
        .publish(Event::settings_changed(
            axle::settings::SettingScope::User,
            "work.autonomy",
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert!(recorder.seen().is_empty());
}

/// Records the events it hears and the resyncs it is asked for.
#[derive(Default)]
pub(crate) struct Recorder {
    events: std::sync::Mutex<Vec<Event>>,
    pub(crate) resyncs: AtomicUsize,
    /// While set, `on_event` waits for a permit (a slow subscriber).
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl Recorder {
    pub(crate) fn gated(gate: Arc<tokio::sync::Semaphore>) -> Self {
        Self {
            gate: Some(gate),
            ..Self::default()
        }
    }

    pub(crate) fn seen(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl EventSubscriber for Recorder {
    async fn on_event(&self, _: &ScopeContext, event: &Event) -> Result<(), SubscriberError> {
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }

    async fn resync(&self, _: &ScopeContext) -> Result<(), SubscriberError> {
        self.resyncs.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
