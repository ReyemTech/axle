//! Chat's reads (`Store::conversation`, `Store::human_unread_counts`) and `service::chat`.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{Actor, Address, Importance, SessionId};
use axle::events::EventBus;
use axle::service::chat::{AgentState, ChatService, Direction, Page, Receipt};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{InboxFilter, MessageService, NewMessage};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::Store;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-27 9:00 UTC);
const INFRA: &str = "github.com/acme/platform-infra";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    msgs: Arc<MessageService>,
    chat: ChatService,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let msgs = Arc::new(MessageService::new(store.clone(), clock.clone()));
        Self {
            chat: ChatService::new(
                store.clone(),
                clock.clone(),
                msgs.clone(),
                EventBus::new(store.clone(), clock.clone()),
                Duration::minutes(2),
            ),
            msgs,
            store,
            clock,
        }
    }

    async fn session(&self, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(INFRA.into()),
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

    async fn to_human(
        &self,
        from: &Resolved,
        body: &str,
        options: &[String],
    ) -> axle::domain::MessageId {
        self.clock.advance(Duration::seconds(1));
        self.msgs
            .send_with_options(
                &Actor::Agent(from.agent.id, from.session.id),
                NewMessage {
                    to: Address::Human,
                    subject: None,
                    body: body.into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
                options,
            )
            .await
            .unwrap()
            .id
    }
}

store_matrix!(conversation_spans_sessions_both_ways, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let first = env.session("mac").await;
    let other = env.session("laptop").await;
    let a = env
        .to_human(&first, "hello from the first session", &[])
        .await;
    env.clock.advance(Duration::seconds(1));
    let h = env
        .chat
        .send(first.agent.id, "hi agent", None)
        .await
        .unwrap()
        .id;
    // A `/clear`: a new session of the same agent goes on in the same conversation.
    let second = env.session("mac").await;
    assert_eq!(second.agent.id, first.agent.id);
    let b = env.to_human(&second, "hello from the second", &[]).await;
    env.to_human(&other, "someone else", &[]).await;

    let items = env
        .store
        .conversation(Some(first.agent.id), None, 10)
        .await
        .unwrap();
    let ids: Vec<_> = items.iter().map(|i| i.message.id).collect();
    assert_eq!(ids, [b, h, a], "newest first, this agent only");
    assert!(items.iter().all(|i| i.agent == first.agent.id));
    assert!(items[0].unread && items[2].unread && !items[1].unread);
    assert!(!items[1].delivered && !items[1].acked);

    // Paging, and every agent at once.
    let older = env
        .store
        .conversation(Some(first.agent.id), Some(h), 10)
        .await
        .unwrap();
    assert_eq!(older.iter().map(|i| i.message.id).collect::<Vec<_>>(), [a]);
    assert_eq!(
        env.store.conversation(None, None, 10).await.unwrap().len(),
        4
    );

    // Unread: agents' direct mail the human neither read nor archived.
    assert_eq!(env.store.human_unread_counts().await.unwrap().chat, 3);
    assert_eq!(env.chat.mark_read(first.agent.id).await.unwrap(), 2);
    assert_eq!(env.store.human_unread_counts().await.unwrap().chat, 1);

    // The agent fetching and acking the human's message moves its receipt.
    env.msgs
        .inbox(&second, InboxFilter::default())
        .await
        .unwrap();
    let conv = env
        .chat
        .conversation(first.agent.id, Page::Latest)
        .await
        .unwrap();
    let mine = conv.messages.iter().find(|m| m.id == h).unwrap();
    assert_eq!(mine.direction, Direction::ToAgent);
    assert_eq!(mine.receipt, Some(Receipt::Delivered));
    env.msgs.ack(Caller::Agent(&second), &[h]).await.unwrap();
    let conv = env
        .chat
        .conversation(first.agent.id, Page::Latest)
        .await
        .unwrap();
    assert_eq!(
        conv.messages.iter().find(|m| m.id == h).unwrap().receipt,
        Some(Receipt::Read)
    );
    // A live update gives only what came after the cursor.
    let after = env
        .chat
        .conversation(first.agent.id, Page::After(h))
        .await
        .unwrap();
    assert_eq!(after.messages.iter().map(|m| m.id).collect::<Vec<_>>(), [b]);
});

store_matrix!(
    chat_lists_agents_with_state_and_thread_answers,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let tasks = TaskService::new(
            env.store.clone(),
            env.clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let task = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: agent.project.as_ref().unwrap().id,
                    title: "Ship chat".into(),
                    body: "b".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        tasks.claim(&agent, task.id).await.unwrap();

        env.clock.advance(Duration::seconds(1));
        let asked = env
            .chat
            .send(agent.agent.id, "how is it going?", None)
            .await
            .unwrap();
        // The agent answers in its task's thread instead of to the human.
        env.clock.advance(Duration::seconds(1));
        let post = env
            .msgs
            .send(
                &Actor::Agent(agent.agent.id, agent.session.id),
                NewMessage {
                    to: Address::Task(task.id),
                    subject: None,
                    body: "tests pass".into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        let conv = env
            .chat
            .conversation(agent.agent.id, Page::Latest)
            .await
            .unwrap();
        let answer = conv.messages.last().unwrap();
        assert_eq!(answer.id, post.id);
        assert_eq!(answer.answers, Some(asked.id));
        assert_eq!(answer.task, Some(task.id));

        let question = env
            .to_human(&agent, "merge it?", &["Yes".into(), "Not yet".into()])
            .await;
        let list = env.chat.list().await.unwrap();
        assert_eq!(list.len(), 1);
        let row = &list[0];
        assert_eq!(row.peer.agent.id, agent.agent.id);
        assert_eq!(row.peer.task.as_ref().map(|t| t.0), Some(task.id));
        assert_eq!(row.last.as_ref().map(|m| m.id), Some(question));
        assert_eq!(row.unread, 1);
        assert_eq!(row.peer.state, AgentState::WaitingOnYou);

        // Gone quiet past presence: offline, and a message to it is queued.
        env.clock.advance(Duration::minutes(10));
        env.chat
            .send(agent.agent.id, "ok", Some(question))
            .await
            .unwrap();
        let peer = env.chat.peer(agent.agent.id).await.unwrap().unwrap();
        assert_eq!(peer.state, AgentState::Offline);
        assert!(peer.state.queues());
        assert_eq!(
            env.store.human_unread_counts().await.unwrap().chat,
            0,
            "a reply archives the question"
        );
    }
);
