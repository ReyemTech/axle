//! Owner question settlement (docs/superpowers/specs/2026-12-20-owner-question-settlement.md):
//! an agent settles its own question to the human, and a new plan version settles the
//! submitter's task-linked questions, on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{Actor, Address, Importance, Message, MessageId, SessionId, Task};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{MessageError, MessageService, NewMessage};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::store::{InboxFilter, Recipient, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-31 9:00 UTC);
const PROJECT: &str = "github.com/acme/platform-infra";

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
                project_key: Some(PROJECT.to_string()),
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

    /// `by`'s message to the human, linked to `task`, with `options`.
    async fn ask(
        &self,
        by: &Resolved,
        task: Option<&Task>,
        options: &[&str],
    ) -> Result<Message, MessageError> {
        let options: Vec<String> = options.iter().map(|o| o.to_string()).collect();
        self.messages
            .send_from_agent(
                &actor(by),
                NewMessage {
                    to: Address::Human,
                    subject: Some("Rebase or wait?".into()),
                    body: "which way?".into(),
                    importance: Importance::High,
                    reply_to: None,
                },
                &options,
                task.map(|t| t.id),
                false,
            )
            .await
    }

    async fn settle(
        &self,
        by: &Resolved,
        to: Address,
        q: MessageId,
    ) -> Result<Message, MessageError> {
        self.messages
            .send_from_agent(
                &actor(by),
                NewMessage {
                    to,
                    subject: None,
                    body: "Rebase: the owner said so in Slack".into(),
                    importance: Importance::Normal,
                    reply_to: Some(q),
                },
                &[],
                None,
                true,
            )
            .await
    }

    /// Message ids open in the human's inbox.
    async fn human_open(&self) -> Vec<MessageId> {
        self.store
            .inbox(Recipient::Human, &InboxFilter::default(), self.clock.now())
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.message.id)
            .collect()
    }

    /// The settlement note of `by`'s message `id`, from the chat history.
    async fn note(&self, by: &Resolved, id: MessageId) -> Option<String> {
        self.store
            .conversation(Some(by.agent.id), None, 100)
            .await
            .unwrap()
            .into_iter()
            .find(|i| i.message.id == id)
            .expect("in the conversation")
            .settled
    }
}

fn actor(r: &Resolved) -> Actor {
    Actor::Agent(r.agent.id, r.session.id)
}

fn bad_settle(e: MessageError) {
    assert!(
        matches!(e, MessageError::BadSettle(_)),
        "expected BadSettle, got {e:?}"
    );
}

store_matrix!(settle_refusals, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let b = env.session("linux").await;
    let q = env.ask(&a, None, &["Rebase", "Wait"]).await.unwrap();

    // Another agent cannot settle a's question.
    bad_settle(env.settle(&b, Address::Human, q.id).await.unwrap_err());
    // A settling answer goes to the human.
    bad_settle(
        env.settle(&a, Address::Agent(b.agent.id), q.id)
            .await
            .unwrap_err(),
    );
    // Not a question: a plain message to the human without options.
    let plain = env.ask(&a, None, &[]).await.unwrap();
    bad_settle(env.settle(&a, Address::Human, plain.id).await.unwrap_err());
    // Not to the human: a's message to b.
    let to_b = env
        .messages
        .send(
            &actor(&a),
            NewMessage {
                to: Address::Agent(b.agent.id),
                subject: None,
                body: "hi".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    bad_settle(env.settle(&a, Address::Human, to_b.id).await.unwrap_err());
    // A task link is only for mail to the human, and the task must exist.
    let e = env
        .messages
        .send_from_agent(
            &actor(&a),
            NewMessage {
                to: Address::Agent(b.agent.id),
                subject: None,
                body: "hi".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
            &[],
            Some(axle::domain::TaskId::new()),
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(e, MessageError::TaskNeedsHuman), "{e:?}");
    let e = env
        .messages
        .send_from_agent(
            &actor(&a),
            NewMessage {
                to: Address::Human,
                subject: None,
                body: "hi".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
            &[],
            Some(axle::domain::TaskId::new()),
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(e, MessageError::NotFound("task")), "{e:?}");

    // Nothing was settled.
    assert!(env.human_open().await.contains(&q.id));
    assert_eq!(env.note(&a, q.id).await, None);
});

store_matrix!(
    settle_is_atomic_and_once,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let q = env.ask(&a, None, &["Rebase", "Wait"]).await.unwrap();
        assert!(env.human_open().await.contains(&q.id));

        let answer = env.settle(&a, Address::Human, q.id).await.unwrap();
        assert_eq!(answer.reply_to, Some(q.id));
        let open = env.human_open().await;
        assert!(!open.contains(&q.id), "the question is archived");
        assert!(open.contains(&answer.id), "the answer reaches the human");
        assert_eq!(
            env.note(&a, q.id).await.as_deref(),
            Some("Rebase: the owner said so in Slack")
        );
        // The question is still in history.
        assert!(env.store.get_message(q.id).await.unwrap().is_some());

        // A second settle is refused and writes nothing.
        let before = env
            .store
            .conversation(Some(a.agent.id), None, 100)
            .await
            .unwrap()
            .len();
        let e = env.settle(&a, Address::Human, q.id).await.unwrap_err();
        assert!(matches!(e, MessageError::AlreadySettled), "{e:?}");
        let after = env
            .store
            .conversation(Some(a.agent.id), None, 100)
            .await
            .unwrap()
            .len();
        assert_eq!(before, after);
    }
);

store_matrix!(new_plan_version_settles_own_questions, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let lead = env.session("mac").await;
    let other = env.session("linux").await;
    let project = lead.project.as_ref().unwrap().id;
    let task = env
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: "split infra".into(),
                body: "do it".into(),
                requires_plan: Some(true),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    match env.tasks.claim(&lead, task.id).await.unwrap() {
        ClaimOutcome::Claimed(_) => {}
        o => panic!("expected Claimed, got {o:?}"),
    }
    let (_, v1) = env
        .tasks
        .propose_plan(&lead, task.id, "plan one".into(), None)
        .await
        .unwrap();
    let mine = env.ask(&lead, Some(&task), &["A", "B"]).await.unwrap();
    assert_eq!(mine.task_id, Some(task.id));
    let unlinked = env.ask(&lead, None, &["A", "B"]).await.unwrap();
    let no_options = env.ask(&lead, Some(&task), &[]).await.unwrap();
    let theirs = env.ask(&other, Some(&task), &["A", "B"]).await.unwrap();

    let (_, v2) = env
        .tasks
        .propose_plan(&lead, task.id, "plan two".into(), None)
        .await
        .unwrap();
    let open = env.human_open().await;
    assert!(!open.contains(&v1.id), "the old plan is archived");
    assert!(open.contains(&v2.id));
    assert!(
        !open.contains(&mine.id),
        "the holder's linked question is settled"
    );
    assert_eq!(
        env.note(&lead, mine.id).await.as_deref(),
        Some("Settled by plan version 2")
    );
    // Questions without the task link or options, and other agents' questions, stay open.
    for id in [unlinked.id, no_options.id, theirs.id] {
        assert!(open.contains(&id), "{id} stays open");
    }
    assert_eq!(env.note(&other, theirs.id).await, None);
});
