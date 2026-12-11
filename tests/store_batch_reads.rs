//! The batch reads pages and API calls use instead of one read per row: each must give, for
//! every listed id at once, exactly what its one-row counterpart gives for that id.

#[macro_use]
mod common;

use std::collections::HashMap;
use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Address, HandoffBy, HandoffTrigger, Importance, MessageKind, SessionId, Task,
    TaskEventKind, TaskId, WakeAttempt, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{MessageService, NewMessage};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{NewHandoff, Store, TaskFilter};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-10 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: TaskService,
    messages: MessageService,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        Self {
            tasks: TaskService::new(
                store.clone(),
                clock.clone(),
                Duration::minutes(15),
                Duration::hours(2),
                Duration::seconds(90),
            ),
            messages: MessageService::new(store.clone(), clock.clone()),
            store,
            clock,
        }
    }

    async fn session(&self, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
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

    async fn task(&self, by: &Resolved, title: &str, parent: Option<TaskId>) -> Task {
        self.tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    parent_id: parent,
                    title: title.into(),
                    body: "body".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn post(&self, by: &Resolved, task: TaskId, body: &str) {
        self.messages
            .send(
                &Actor::Agent(by.agent.id, by.session.id),
                NewMessage {
                    to: Address::Task(task),
                    subject: None,
                    body: body.into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }

    fn tick(&self) {
        self.clock.advance(Duration::minutes(1));
    }
}

store_matrix!(
    check_token_scopes_is_check_token_and_token_scopes,
    |store: Arc<dyn Store>| async move {
        let id = common::token(&*store).await;
        let hash = format!("test-hash-{id}");
        let (got, scopes) = store.check_token_scopes(&hash).await.unwrap().unwrap();
        assert_eq!(Some(got), store.check_token(&hash).await.unwrap());
        assert_eq!(scopes, store.token_scopes(id).await.unwrap());
        assert!(!scopes.is_empty());
        assert!(
            store
                .check_token_scopes("no-such-hash")
                .await
                .unwrap()
                .is_none()
        );
        // A revocation refuses at once: nothing is cached below the service.
        store.revoke_token(id, T0).await.unwrap();
        assert!(store.check_token_scopes(&hash).await.unwrap().is_none());
        assert!(store.check_token(&hash).await.unwrap().is_none());
    }
);

store_matrix!(
    latest_events_and_events_of_kind_match_the_per_task_reads,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let a = env.session("mac").await;
        let t1 = env.task(&a, "one", None).await;
        let t2 = env.task(&a, "two", None).await;
        let quiet = env.task(&a, "three", None).await;
        for (t, n) in [(t1.id, 3), (t2.id, 1)] {
            for i in 0..n {
                env.tick();
                env.tasks.claim(&a, t).await.unwrap();
                env.tasks
                    .edit(&a, t, Some(format!("title {i}")), None)
                    .await
                    .unwrap();
                env.tasks.release(&a, t, None).await.unwrap();
            }
        }
        let ids = [t1.id, t2.id, quiet.id];
        for kind in [
            TaskEventKind::Claimed,
            TaskEventKind::Edited,
            TaskEventKind::Blocked,
        ] {
            let latest: HashMap<TaskId, _> = store
                .latest_task_events(&ids, kind)
                .await
                .unwrap()
                .into_iter()
                .map(|e| (e.task_id, e))
                .collect();
            let all = store.task_events_of_kind(&ids, kind).await.unwrap();
            for id in ids {
                let one = store
                    .task_events_page(id, Some(kind), None, 1)
                    .await
                    .unwrap()
                    .into_iter()
                    .next();
                assert_eq!(latest.get(&id), one.as_ref(), "{kind:?} of {id}");
                let mine: Vec<_> = all.iter().filter(|e| e.task_id == id).cloned().collect();
                let expected: Vec<_> = store
                    .task_events(id)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|e| e.kind == kind)
                    .collect();
                assert_eq!(mine, expected, "{kind:?} of {id}");
            }
        }
        assert!(
            store
                .latest_task_events(&[], TaskEventKind::Claimed)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    task_activity_and_latest_thread_messages_match_the_per_task_reads,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let a = env.session("mac").await;
        let held = env.task(&a, "held", None).await;
        let posted = env.task(&a, "posted", None).await;
        env.tick();
        env.tasks.claim(&a, held.id).await.unwrap();
        env.tick();
        env.post(&a, posted.id, "first").await;
        env.tick();
        env.post(&a, posted.id, "second").await;
        store
            .touch_tool_call(a.session.id, env.clock.now() + Duration::minutes(5))
            .await
            .unwrap();
        let ids = [held.id, posted.id, TaskId::new()];
        let got: HashMap<TaskId, _> = store
            .task_activity(&ids)
            .await
            .unwrap()
            .into_iter()
            .map(|a| (a.task_id, a))
            .collect();
        // An unknown task is absent.
        assert_eq!(got.len(), 2);
        for id in [held.id, posted.id] {
            let task = store.get_task(id).await.unwrap().unwrap();
            let tool = match task.owner_session_id {
                Some(s) => store
                    .get_session(s)
                    .await
                    .unwrap()
                    .map(|s| s.last_tool_call_at),
                None => None,
            };
            let event = store
                .task_events(id)
                .await
                .unwrap()
                .into_iter()
                .rev()
                .find(|e| !e.kind.is_needs_you())
                .map(|e| e.at);
            let post = store
                .task_thread_page(id, None, 1)
                .await
                .unwrap()
                .first()
                .map(|m| m.created_at);
            let a = &got[&id];
            assert_eq!(a.owner_tool_call_at, tool, "{id}");
            assert_eq!(a.last_event_at, event, "{id}");
            assert_eq!(a.last_post_at, post, "{id}");
        }
        assert!(got[&held.id].owner_tool_call_at.is_some());
        assert!(got[&posted.id].last_post_at.is_some());

        // The newest message of a kind in each thread.
        let latest = store
            .latest_thread_messages(&ids, MessageKind::Message)
            .await
            .unwrap();
        for id in ids {
            let expected = store
                .task_thread(id)
                .await
                .unwrap()
                .into_iter()
                .rev()
                .find(|m| m.kind == MessageKind::Message);
            let mine = latest.iter().find(|m| m.task_id == Some(id));
            assert_eq!(mine, expected.as_ref(), "{id}");
        }
        assert!(
            store
                .latest_thread_messages(&ids, MessageKind::Plan)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    children_and_sessions_match_the_per_row_reads,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let p1 = env.task(&a, "parent one", None).await;
        let p2 = env.task(&a, "parent two", None).await;
        let lone = env.task(&a, "no children", None).await;
        for (p, n) in [(p1.id, 3), (p2.id, 1)] {
            for i in 0..n {
                env.tick();
                env.task(&a, &format!("child {i}"), Some(p)).await;
            }
        }
        let parents = [p1.id, p2.id, lone.id];
        let all = store.children_of(&parents).await.unwrap();
        for p in parents {
            let mine: Vec<_> = all
                .iter()
                .filter(|t| t.parent_id == Some(p))
                .cloned()
                .collect();
            let expected = store
                .list_tasks(&TaskFilter {
                    parent: Some(p),
                    ..TaskFilter::default()
                })
                .await
                .unwrap();
            assert_eq!(mine, expected, "children of {p}");
        }
        assert_eq!(all.len(), 4);

        let ids = [a.session.id, b.session.id, SessionId::new()];
        let mut got = store.get_sessions(&ids).await.unwrap();
        got.sort_by_key(|s| s.id);
        let mut expected = Vec::new();
        for id in ids {
            expected.extend(store.get_session(id).await.unwrap());
        }
        expected.sort_by_key(|s| s.id);
        assert_eq!(got, expected);
        assert_eq!(got.len(), 2);
    }
);

store_matrix!(
    last_wakes_and_session_handoffs_match_the_per_session_reads,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let quiet = env.session("studio").await;
        for (s, n) in [(a.session.id, 2), (b.session.id, 1)] {
            for _ in 0..n {
                env.tick();
                store
                    .insert_wake_attempt(&WakeAttempt {
                        id: uuid::Uuid::now_v7(),
                        kind: WakeKind::Wake,
                        trigger: WakeTrigger::HumanPost,
                        task_id: None,
                        session_id: Some(s),
                        from_agent_id: None,
                        runner_id: None,
                        run_id: None,
                        outcome: WakeOutcome::Sent,
                        detail: None,
                        pr_url: None,
                        at: env.clock.now(),
                    })
                    .await
                    .unwrap();
            }
        }
        let ids = [a.session.id, b.session.id, quiet.session.id];
        let wakes = store.last_wakes_sent(&ids).await.unwrap();
        assert_eq!(wakes.len(), 2);
        for id in ids {
            let mine = wakes.iter().find(|w| w.session_id == Some(id));
            assert_eq!(
                mine,
                store.last_wake_sent(id).await.unwrap().as_ref(),
                "{id}"
            );
        }

        let h = store
            .create_handoff(&NewHandoff {
                session: a.session.id,
                agent: a.agent.id,
                project: a.agent.project_id.unwrap(),
                trigger: HandoffTrigger::Human,
                by: HandoffBy::Human,
                task: None,
                context_percent: None,
                detail: None,
                now: env.clock.now(),
            })
            .await
            .unwrap()
            .expect("created");
        let rows = store.handoffs_of_sessions(&ids).await.unwrap();
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![h.id]);
        assert_eq!(
            store
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .map(|h| h.id),
            Some(h.id)
        );
        assert!(
            store
                .handoffs_of_sessions(&[quiet.session.id])
                .await
                .unwrap()
                .is_empty()
        );
    }
);
