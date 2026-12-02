//! Task priority in `TaskService`: set on create, request and update; no inheritance; only
//! the human sets or clears `urgent`.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Address, Eligibility, Importance, Message, MessageId, MessageKind, Priority, ProjectId,
    SessionId, Task, TaskEventKind, TaskId, TaskStatus,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{
    Caller, ClaimOutcome, NewRequest, NewTask, Placement, TaskError, TaskService,
};
use axle::store::{Store, TaskFilter};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-02 9:00 UTC);
const HOME: &str = "github.com/reyemtech/axle";
const OTHER: &str = "github.com/reyemtech/other";
const URGENT_REFUSAL: &str =
    "only the human can set or change an urgent priority; use high, or ask the human";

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

    async fn session_in(&self, project: &str, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(project.into()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    async fn create(
        &self,
        by: Caller<'_>,
        project: ProjectId,
        parent: Option<TaskId>,
        priority: Option<Priority>,
    ) -> Result<Task, TaskError> {
        self.clock.advance(Duration::seconds(1));
        self.svc
            .create(
                by,
                NewTask {
                    project_id: project,
                    parent_id: parent,
                    title: "build the api".into(),
                    body: "the whole api".into(),
                    priority,
                    ..NewTask::default()
                },
            )
            .await
    }

    async fn get(&self, id: TaskId) -> Task {
        self.store.get_task(id).await.unwrap().unwrap()
    }

    async fn count(&self, project: ProjectId) -> u64 {
        self.store
            .count_tasks(&TaskFilter {
                project: Some(project),
                ..TaskFilter::default()
            })
            .await
            .unwrap()
    }

    async fn priority_events(&self, id: TaskId) -> usize {
        self.store
            .task_events(id)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == TaskEventKind::PriorityChanged)
            .count()
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

fn claimed(outcome: ClaimOutcome) -> Task {
    match outcome {
        ClaimOutcome::Claimed(t) => t,
        other => panic!("expected Claimed, got {other:?}"),
    }
}

fn request(project: ProjectId, title: &str, priority: Priority) -> NewRequest {
    NewRequest {
        project_id: project,
        title: title.into(),
        body: "please".into(),
        eligibility: Eligibility::default(),
        importance: Importance::High,
        parent_id: None,
        priority,
    }
}

store_matrix!(create_with_priority, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session_in(HOME, "mac").await;
    let home = project_of(&a);

    let t = env
        .create(Caller::Human, home, None, Some(Priority::Urgent))
        .await
        .unwrap();
    assert_eq!(t.priority, Priority::Urgent);
    assert_eq!(env.get(t.id).await.priority, Priority::Urgent);

    let t = env
        .create(Caller::Agent(&a), home, None, Some(Priority::High))
        .await
        .unwrap();
    assert_eq!(env.get(t.id).await.priority, Priority::High);

    let t = env
        .create(Caller::Agent(&a), home, None, None)
        .await
        .unwrap();
    assert_eq!(env.get(t.id).await.priority, Priority::Normal);

    let before = env.count(home).await;
    let err = env
        .create(Caller::Agent(&a), home, None, Some(Priority::Urgent))
        .await
        .unwrap_err();
    assert!(matches!(err, TaskError::UrgentHumanOnly), "{err:?}");
    assert_eq!(err.to_string(), URGENT_REFUSAL);
    assert_eq!(env.count(home).await, before, "nothing written");
});

store_matrix!(
    subtask_does_not_inherit,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_in(HOME, "mac").await;
        let home = project_of(&a);
        let parent = env
            .create(Caller::Human, home, None, Some(Priority::Urgent))
            .await
            .unwrap();
        let child = env
            .create(Caller::Agent(&a), home, Some(parent.id), None)
            .await
            .unwrap();
        assert_eq!(child.parent_id, Some(parent.id));
        assert_eq!(env.get(child.id).await.priority, Priority::Normal);
        let child = env
            .create(
                Caller::Agent(&a),
                home,
                Some(parent.id),
                Some(Priority::Low),
            )
            .await
            .unwrap();
        assert_eq!(env.get(child.id).await.priority, Priority::Low);
    }
);

store_matrix!(parent_above_takes_running_priority, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session_in(HOME, "mac").await;
    let home = project_of(&a);
    let x = env
        .create(Caller::Agent(&a), home, None, Some(Priority::High))
        .await
        .unwrap();
    claimed(env.svc.claim(&a, x.id).await.unwrap());
    // A progress post by its holder: X now has work of its own.
    env.clock.advance(Duration::seconds(1));
    env.store
        .insert_message(
            &Message {
                id: MessageId::new(),
                project_id: Some(home),
                from: Actor::Agent(a.agent.id, a.session.id),
                to: Address::Task(x.id),
                subject: None,
                body: "progress: half done".into(),
                importance: Importance::Normal,
                task_id: Some(x.id),
                reply_to: None,
                created_at: env.clock.now(),
                kind: MessageKind::Message,
                options: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    env.clock.advance(Duration::seconds(1));
    let created = env
        .svc
        .create_placed(
            Caller::Agent(&a),
            NewTask {
                project_id: home,
                parent_id: Some(x.id),
                title: "write the docs".into(),
                body: "docs".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let Placement::NewParent { parent, beside } = &created.placement else {
        panic!("expected a new parent, got {:?}", created.placement);
    };
    assert_eq!(beside.id, x.id);
    assert_eq!(parent.priority, Priority::High);
    assert_eq!(env.get(parent.id).await.priority, Priority::High);
    // The subtask itself does not inherit.
    assert_eq!(env.get(created.task.id).await.priority, Priority::Normal);
});

store_matrix!(request_with_priority, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session_in(HOME, "mac").await;
    let b = env.session_in(OTHER, "linux").await;
    let other = project_of(&b);

    let first = env
        .svc
        .request(&a, request(other, "add an endpoint", Priority::High))
        .await
        .unwrap();
    assert_eq!(first.task.priority, Priority::High);
    assert_eq!(env.get(first.task.id).await.priority, Priority::High);
    // The first thread message keeps the request's own importance.
    let thread = env.store.task_thread(first.task.id).await.unwrap();
    assert_eq!(thread[0].importance, Importance::High);

    // A duplicate inside the dedupe window returns the existing one unchanged.
    let again = env
        .svc
        .request(&a, request(other, "add an endpoint", Priority::Low))
        .await
        .unwrap();
    assert_eq!(again.task.id, first.task.id);
    assert_eq!(again.task.priority, Priority::High);
    assert_eq!(env.get(first.task.id).await.priority, Priority::High);

    // An agent cannot ask for urgent; nothing is written.
    let before = env.count(other).await;
    let err = env
        .svc
        .request(&a, request(other, "fix prod", Priority::Urgent))
        .await
        .unwrap_err();
    assert!(matches!(err, TaskError::UrgentHumanOnly), "{err:?}");
    assert_eq!(env.count(other).await, before);
});

/// The cases both `set_priority_errors` and `check_priority_matches_set` walk: the caller,
/// the task and the priority asked for, and the error `set_priority` must give (`None`: ok).
struct Case {
    name: &'static str,
    by: Option<Resolved>,
    task: TaskId,
    priority: Priority,
    expect: Option<&'static str>,
}

async fn cases(env: &Env) -> Vec<Case> {
    let creator = env.session_in(HOME, "mac").await;
    let holder = env.session_in(HOME, "linux").await;
    let stranger = env.session_in(HOME, "pi").await;
    let home = project_of(&creator);
    let mk = |p: Option<Priority>| env.create(Caller::Agent(&creator), home, None, p);

    let plain = mk(None).await.unwrap();
    let same = mk(None).await.unwrap();
    let held = mk(None).await.unwrap();
    claimed(env.svc.claim(&holder, held.id).await.unwrap());
    let released = mk(None).await.unwrap();
    claimed(env.svc.claim(&holder, released.id).await.unwrap());
    env.svc.release(&holder, released.id, None).await.unwrap();
    let urgent = env
        .create(Caller::Human, home, None, Some(Priority::Urgent))
        .await
        .unwrap();
    let urgent_held = env
        .create(Caller::Human, home, None, Some(Priority::Urgent))
        .await
        .unwrap();
    claimed(env.svc.claim(&holder, urgent_held.id).await.unwrap());
    let closed = mk(None).await.unwrap();
    env.svc
        .cancel(Caller::Agent(&creator), closed.id)
        .await
        .unwrap();

    let c = |name, by: &Resolved, task: &Task, priority, expect| Case {
        name,
        by: Some(by.clone()),
        task: task.id,
        priority,
        expect,
    };
    vec![
        c("creator high", &creator, &plain, Priority::High, None),
        c("holder low", &holder, &held, Priority::Low, None),
        c("same value", &stranger, &same, Priority::Normal, None),
        c(
            "stranger",
            &stranger,
            &plain,
            Priority::Low,
            Some("not the owner of this task"),
        ),
        c(
            "held before",
            &holder,
            &released,
            Priority::High,
            Some("lease lost: another session now owns this task"),
        ),
        c(
            "closed",
            &creator,
            &closed,
            Priority::High,
            Some("the task is cancelled"),
        ),
        c(
            "creator urgent",
            &creator,
            &plain,
            Priority::Urgent,
            Some(URGENT_REFUSAL),
        ),
        c(
            "creator clears urgent",
            &creator,
            &urgent,
            Priority::High,
            Some(URGENT_REFUSAL),
        ),
        c(
            "holder clears urgent",
            &holder,
            &urgent_held,
            Priority::Normal,
            Some(URGENT_REFUSAL),
        ),
        Case {
            name: "missing",
            by: Some(creator.clone()),
            task: TaskId::new(),
            priority: Priority::High,
            expect: Some("task not found"),
        },
        Case {
            name: "human clears urgent",
            by: None,
            task: urgent.id,
            priority: Priority::Low,
            expect: None,
        },
        Case {
            name: "human sets urgent",
            by: None,
            task: plain.id,
            priority: Priority::Urgent,
            expect: None,
        },
    ]
}

store_matrix!(set_priority_errors, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    for case in cases(&env).await {
        let by = match &case.by {
            Some(r) => Caller::Agent(r),
            None => Caller::Human,
        };
        let before = match env.store.get_task(case.task).await.unwrap() {
            Some(t) => Some((t.priority, env.priority_events(t.id).await)),
            None => None,
        };
        let got = env.svc.set_priority(by, case.task, case.priority).await;
        match (case.expect, got) {
            (None, Ok(task)) => {
                assert_eq!(task.priority, case.priority, "{}", case.name);
                let (old, events) = before.unwrap();
                let added = usize::from(old != case.priority);
                assert_eq!(
                    env.priority_events(task.id).await,
                    events + added,
                    "{}: one event per change, none for the same value",
                    case.name
                );
            }
            (Some(want), Err(e)) => {
                assert_eq!(e.to_string(), want, "{}", case.name);
                if let Some((old, events)) = before {
                    assert_eq!(env.get(case.task).await.priority, old, "{}", case.name);
                    assert_eq!(env.priority_events(case.task).await, events);
                }
            }
            (want, got) => panic!("{}: expected {want:?}, got {got:?}", case.name),
        }
    }
});

store_matrix!(
    set_priority_records_history,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session_in(HOME, "mac").await;
        let t = env
            .create(Caller::Agent(&a), project_of(&a), None, None)
            .await
            .unwrap();
        let changed = env
            .svc
            .set_priority(Caller::Agent(&a), t.id, Priority::High)
            .await
            .unwrap();
        assert_eq!(changed.priority, Priority::High);
        assert_eq!(changed.version, t.version + 1);
        let events = env.store.task_events(t.id).await.unwrap();
        let e = events
            .iter()
            .find(|e| e.kind == TaskEventKind::PriorityChanged)
            .unwrap();
        assert_eq!(e.actor, Actor::Agent(a.agent.id, a.session.id));
        assert_eq!(
            e.payload,
            Some(serde_json::json!({"priority": "high", "previous_priority": "normal"}))
        );
        assert_eq!(
            e.note.as_deref(),
            Some("priority changed from normal to high")
        );
        let same = env
            .svc
            .set_priority(Caller::Agent(&a), t.id, Priority::High)
            .await
            .unwrap();
        assert_eq!(same.version, changed.version);
        assert_eq!(env.priority_events(t.id).await, 1);
        assert_eq!(env.get(t.id).await.status, TaskStatus::Open);
    }
);

store_matrix!(
    check_priority_matches_set,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        for case in cases(&env).await {
            // `check_priority` is the agent-side pre-check.
            let Some(by) = &case.by else { continue };
            let checked = env.svc.check_priority(by, case.task, case.priority).await;
            let set = env
                .svc
                .set_priority(Caller::Agent(by), case.task, case.priority)
                .await;
            assert_eq!(
                checked.as_ref().err().map(ToString::to_string),
                set.as_ref().err().map(ToString::to_string),
                "{}",
                case.name
            );
        }
    }
);
