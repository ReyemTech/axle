//! Machine names (docs/superpowers/specs/2026-11-29-machine-names-design.md): which token
//! reports which host, the clash check, and renaming a machine's agents with the fold.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{Actor, Address, Importance, SessionId, TaskStatus, TokenId};
use axle::service::hosts::{HostError, HostService};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{InboxFilter, MessageService, NewMessage};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService};
use axle::store::{HOST_RECENT, Store, host_taken_by};
use time::Duration;
use time::macros::datetime;

const KEY: &str = "github.com/acme/web";
const FOLDER: &str = "0123456789abcdef";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    msgs: MessageService,
    tasks: TaskService,
    hosts: HostService,
}

impl Env {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(datetime!(2026-11-29 9:00 UTC)));
        Self {
            msgs: MessageService::new(store.clone(), clock.clone()),
            tasks: TaskService::new(
                store.clone(),
                clock.clone(),
                Duration::minutes(15),
                Duration::hours(2),
                Duration::seconds(90),
            ),
            hosts: HostService::new(store.clone(), clock.clone()),
            store,
            clock,
        }
    }

    async fn session(&self, token: TokenId, key: &str, host: &str, harness: &str) -> Resolved {
        self.session_in(token, key, None, host, harness).await
    }

    async fn session_in(
        &self,
        token: TokenId,
        key: &str,
        folder: Option<&str>,
        host: &str,
        harness: &str,
    ) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: folder.map(str::to_string),
                host: host.into(),
                harness: harness.into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    async fn broadcast(&self, from: &Resolved, body: &str) {
        self.clock.advance(Duration::seconds(1));
        self.msgs
            .send(
                &Actor::Agent(from.agent.id, from.session.id),
                NewMessage {
                    to: Address::Project(from.agent.project_id.unwrap()),
                    subject: Some("note".into()),
                    body: body.into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }

    async fn inbox_bodies(&self, r: &Resolved) -> Vec<String> {
        self.msgs
            .inbox(r, InboxFilter::default())
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.message.body)
            .collect()
    }
}

store_matrix!(
    host_uses_reports_each_token_and_skips_revoked,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let a = common::token(&*env.store).await;
        let b = common::token(&*env.store).await;
        env.session(a, KEY, "Mac", "claude-code").await;
        env.session(b, KEY, "Mac", "codex").await;
        let since = env.clock.now() - HOST_RECENT;
        let uses = env.store.host_uses(since).await.unwrap();
        let mac: Vec<TokenId> = uses
            .iter()
            .filter(|u| u.host == "Mac")
            .map(|u| u.token)
            .collect();
        assert_eq!(mac.len(), 2, "{uses:?}");
        assert!(mac.contains(&a) && mac.contains(&b));
        assert_eq!(host_taken_by(&uses, "Mac", Some(a), since).len(), 1);
        assert!(host_taken_by(&uses, "MacMini", Some(a), since).is_empty());

        // The clash check: `a` re-logging in is fine only once `b` is out of the picture.
        assert!(matches!(
            env.hosts.check("Mac", Some(a)).await,
            Err(HostError::Taken(_))
        ));
        env.store.revoke_token(b, env.clock.now()).await.unwrap();
        env.hosts.check("Mac", Some(a)).await.unwrap();
        // A new machine (no token yet) still collides with `a`.
        assert!(env.hosts.check("Mac", None).await.is_err());

        // Old sessions stop counting.
        env.clock.advance(HOST_RECENT + Duration::minutes(1));
        env.hosts.check("Mac", None).await.unwrap();
    }
);

store_matrix!(rename_folds_agents_and_keeps_history, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let mine = common::token(&*env.store).await;
    let other = common::token(&*env.store).await;
    let a = env.session(mine, KEY, "Mac", "claude-code").await;
    let peer = env.session(other, KEY, "build-01", "codex").await;
    let task = env
        .tasks
        .create(
            Caller::Agent(&a),
            NewTask {
                project_id: a.agent.project_id.unwrap(),
                title: "mine".into(),
                body: "body".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        env.tasks.claim(&a, task.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.broadcast(&peer, "unread before the rename").await;

    let (name, done) = env.hosts.rename(mine, " MacMini ").await.unwrap();
    assert_eq!(name, "MacMini");
    assert_eq!(done.agents.len(), 1);
    let moved = &done.agents[0];
    assert_eq!(moved.from, a.agent.id);
    assert!(!moved.shared);

    // The old id resolves to the new agent; the new one carries the new host.
    let now = env.store.get_agent(a.agent.id).await.unwrap().unwrap();
    assert_eq!(now.id, moved.to);
    assert_eq!(now.host, "MacMini");
    assert_eq!(now.harness, "claude-code");
    // The running session and the claim followed.
    let s = env.store.get_session(a.session.id).await.unwrap().unwrap();
    assert_eq!(s.agent_id, moved.to);
    let t = env.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Claimed);
    assert_eq!(t.owner_agent_id, Some(moved.to));

    // The next session under the new name is the same agent, with the unread mail.
    let b = env.session(mine, KEY, "MacMini", "claude-code").await;
    assert_eq!(b.agent.id, moved.to);
    assert_eq!(env.inbox_bodies(&b).await, vec!["unread before the rename"]);
    // A bridge still on the old name lands on the new agent too.
    let late = env.session(mine, KEY, "Mac", "claude-code").await;
    assert_eq!(late.session.agent_id, moved.to);
    // The machine now reports the new name, and the old one stays reserved for it.
    let since = env.clock.now() - HOST_RECENT;
    let uses = env.store.host_uses(since).await.unwrap();
    assert!(
        uses.iter()
            .any(|u| u.host == "Mac" && u.token == mine && u.renamed_from),
        "{uses:?}"
    );
    assert!(
        env.hosts.check("Mac", Some(other)).await.is_err(),
        "another machine took a renamed-away name"
    );
    // The peer was not touched.
    let p = env.store.get_agent(peer.agent.id).await.unwrap().unwrap();
    assert_eq!(p.host, "build-01");
    assert_eq!(p.id, peer.agent.id);
});

store_matrix!(rename_back_revives_the_old_agent, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let mine = common::token(&*env.store).await;
    let a = env.session(mine, KEY, "Mac", "claude-code").await;
    let (_, first) = env.hosts.rename(mine, "MacMini").await.unwrap();
    let mini = first.agents[0].to;
    let (_, back) = env.hosts.rename(mine, "Mac").await.unwrap();
    assert_eq!(back.agents.len(), 1);
    assert_eq!(back.agents[0].from, mini);
    assert_eq!(back.agents[0].to, a.agent.id, "the original row came back");
    assert_eq!(
        env.store.get_agent(mini).await.unwrap().unwrap().id,
        a.agent.id
    );
    let again = env.session(mine, KEY, "Mac", "claude-code").await;
    assert_eq!(again.agent.id, a.agent.id);
    // Renaming to the current name is a no-op.
    let (_, none) = env.hosts.rename(mine, "Mac").await.unwrap();
    assert!(none.agents.is_empty());
});

store_matrix!(rename_to_a_name_in_use_is_refused, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let mine = common::token(&*env.store).await;
    let other = common::token(&*env.store).await;
    let a = env.session(mine, KEY, "Mac", "claude-code").await;
    env.session(other, KEY, "MacMini", "claude-code").await;
    assert!(matches!(
        env.hosts.rename(mine, "MacMini").await,
        Err(HostError::Taken(_))
    ));
    assert!(matches!(
        env.hosts.rename(mine, "  ").await,
        Err(HostError::Invalid(_))
    ));
    // Nothing moved.
    let now = env.store.get_agent(a.agent.id).await.unwrap().unwrap();
    assert_eq!(now.host, "Mac");
});

store_matrix!(
    shared_agent_moves_only_this_machines_sessions,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let first = common::token(&*env.store).await;
        let second = common::token(&*env.store).await;
        // Two Macs both called "Mac": one agent, sessions from two tokens at once.
        let a = env.session(first, KEY, "Mac", "claude-code").await;
        env.clock.advance(Duration::seconds(5));
        let b = env.session(second, KEY, "Mac", "claude-code").await;
        assert_eq!(a.agent.id, b.agent.id);
        env.clock.advance(Duration::seconds(5));
        env.store
            .touch_heartbeat(a.session.id, env.clock.now())
            .await
            .unwrap();

        // Renaming the second Mac: the first keeps "Mac" and its history.
        env.store
            .rename_host(second, "MacMini", env.clock.now())
            .await
            .map(|done| {
                assert_eq!(done.agents.len(), 1);
                assert!(done.agents[0].shared);
            })
            .unwrap();
        let old = env.store.get_agent(a.agent.id).await.unwrap().unwrap();
        assert_eq!(old.id, a.agent.id, "the shared agent was folded");
        assert_eq!(old.host, "Mac");
        let sa = env.store.get_session(a.session.id).await.unwrap().unwrap();
        assert_eq!(sa.agent_id, a.agent.id);
        let sb = env.store.get_session(b.session.id).await.unwrap().unwrap();
        assert_ne!(sb.agent_id, a.agent.id);
        let new = env.store.get_agent(sb.agent_id).await.unwrap().unwrap();
        assert_eq!(new.host, "MacMini");
    }
);

store_matrix!(sequential_tokens_are_one_machine, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let old = common::token(&*env.store).await;
    let a = env.session(old, KEY, "Mac", "claude-code").await;
    // A re-login later mints a new token; the old one is never used again.
    env.clock.advance(Duration::hours(1));
    let new = common::token(&*env.store).await;
    env.session(new, KEY, "Mac", "claude-code").await;
    let (_, done) = env.hosts.rename(new, "MacMini").await.unwrap();
    assert_eq!(done.agents.len(), 1);
    assert!(!done.agents[0].shared, "a re-login is not another machine");
    let now = env.store.get_agent(a.agent.id).await.unwrap().unwrap();
    assert_eq!(now.host, "MacMini");
});

store_matrix!(local_project_follows_its_machine, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let mine = common::token(&*env.store).await;
    let a = env
        .session_in(mine, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
        .await;
    let project = a.project.clone().unwrap();
    assert_eq!(project.local_host.as_deref(), Some("Mac"));
    let (_, done) = env.hosts.rename(mine, "MacMini").await.unwrap();
    assert_eq!(done.local_projects, 1);

    // The renamed bridge sends the new host with the same folder: same project, same
    // (folded) agent.
    let b = env
        .session_in(
            mine,
            "local/MacMini/web",
            Some(FOLDER),
            "MacMini",
            "claude-code",
        )
        .await;
    assert_eq!(b.project.as_ref().unwrap().id, project.id);
    assert_eq!(b.agent.id, done.agents[0].to);
    // A bridge still on the old name finds it too, through the alias.
    let late = env
        .session_in(mine, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
        .await;
    assert_eq!(late.project.as_ref().unwrap().id, project.id);
    assert_eq!(late.session.agent_id, done.agents[0].to);
});
