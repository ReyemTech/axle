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
use axle::store::{DelegationDispatch, DelegationQuery, HOST_RECENT, Store, host_taken_by};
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
    /// A subagent dispatch recorded by `by`'s session; the delegation's id.
    async fn delegate(&self, by: &Resolved, call: &str) -> axle::domain::DelegationId {
        self.store
            .record_delegation(&DelegationDispatch {
                session: by.session.id,
                agent: by.agent.id,
                project: by.project.as_ref().map(|p| p.id),
                call_id: Some(call),
                description: "review",
                brief: "review the store",
                model: None,
                subagent_type: None,
                isolation: None,
                task_hints: &[],
                launch: None,
                now: self.clock.now(),
            })
            .await
            .unwrap()
            .id
    }

    async fn delegations_of(
        &self,
        agent: axle::domain::AgentId,
    ) -> Vec<axle::domain::DelegationId> {
        self.store
            .list_delegations(
                &DelegationQuery {
                    agent: Some(agent),
                    ..DelegationQuery::default()
                },
                self.clock.now(),
            )
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect()
    }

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
        self.call(token, key, folder, host, harness, SessionId::new())
            .await
            .unwrap()
    }

    /// One tool call of session `session` (what the bridge sends every time).
    async fn call(
        &self,
        token: TokenId,
        key: &str,
        folder: Option<&str>,
        host: &str,
        harness: &str,
        session: SessionId,
    ) -> Result<Resolved, axle::service::identity::IdentityError> {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: folder.map(str::to_string),
                host: host.into(),
                harness: harness.into(),
                session,
                token,
            },
        )
        .await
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

        // The split machine's running bridge still sends "Mac": its next tool call keeps
        // working, on the new agent, without a restart.
        let next = env
            .call(second, KEY, None, "Mac", "claude-code", b.session.id)
            .await
            .expect("the running session keeps working");
        assert_eq!(next.agent.id, new.id);
        assert_eq!(next.agent.host, "MacMini");
        // A new session of that bridge lands there too; the other Mac is untouched.
        let fresh = env.session(second, KEY, "Mac", "claude-code").await;
        assert_eq!(fresh.agent.id, new.id);
        let other = env
            .call(first, KEY, None, "Mac", "claude-code", a.session.id)
            .await
            .unwrap();
        assert_eq!(other.agent.id, a.agent.id);
    }
);

store_matrix!(
    local_project_with_an_unadopted_remote_survives_a_rename,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let mine = common::token(&*env.store).await;
        let local = env
            .session_in(mine, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        let project = local.project.clone().unwrap();
        // The folder gains a git remote, never adopted: its sessions stay on the local project.
        let running = env
            .session_in(mine, KEY, Some(FOLDER), "Mac", "claude-code")
            .await;
        assert_eq!(running.project.as_ref().unwrap().id, project.id);

        let (_, done) = env.hosts.rename(mine, "MacMini").await.unwrap();
        assert_eq!(done.local_projects, 1);
        // The running bridge (old host, git key, same folder) keeps its project and agent.
        let next = env
            .call(
                mine,
                KEY,
                Some(FOLDER),
                "Mac",
                "claude-code",
                running.session.id,
            )
            .await
            .expect("the running session keeps working");
        assert_eq!(next.project.as_ref().unwrap().id, project.id);
        assert_eq!(next.agent.id, done.agents[0].to);
        // The folder alias alone (a token without the machine's alias) still finds it.
        let found = env.store.find_local_project("Mac", FOLDER).await.unwrap();
        assert_eq!(found.map(|p| p.id), Some(project.id));
        // After the restart, the new name finds it too.
        let after = env
            .session_in(mine, KEY, Some(FOLDER), "MacMini", "claude-code")
            .await;
        assert_eq!(after.project.as_ref().unwrap().id, project.id);
    }
);

store_matrix!(
    a_renamed_away_name_stays_reserved_after_revoke,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let mine = common::token(&*env.store).await;
        let a = env.session(mine, KEY, "Mac", "claude-code").await;
        env.hosts.rename(mine, "MacMini").await.unwrap();
        env.store.revoke_token(mine, env.clock.now()).await.unwrap();
        // Long after, with the renamed machine's token gone, "Mac" still leads to its agent.
        env.clock.advance(HOST_RECENT + Duration::days(1));
        let Err(HostError::Taken(why)) = env.hosts.check("Mac", None).await else {
            panic!("a renamed-away name was released");
        };
        assert!(why.contains("renamed from Mac to MacMini"), "{why}");
        assert_eq!(
            env.store.get_agent(a.agent.id).await.unwrap().unwrap().host,
            "MacMini"
        );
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

store_matrix!(
    split_in_a_local_folder_keeps_running_sessions,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let first = common::token(&*env.store).await;
        let second = common::token(&*env.store).await;
        // Two Macs called "Mac", the same folder path: one local project, one agent.
        let a = env
            .session_in(first, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        env.clock.advance(Duration::seconds(5));
        let b = env
            .session_in(second, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        // The second Mac also works in the folder after it gained an (unadopted) remote.
        let b_git = env
            .session_in(second, KEY, Some(FOLDER), "Mac", "claude-code")
            .await;
        let local = a.project.clone().unwrap();
        assert_eq!(b.agent.id, a.agent.id);
        assert_eq!(b_git.project.as_ref().unwrap().id, local.id);
        env.clock.advance(Duration::seconds(5));
        env.store
            .touch_heartbeat(a.session.id, env.clock.now())
            .await
            .unwrap();

        let (_, done) = env.hosts.rename(second, "MacMini").await.unwrap();
        assert!(done.agents.iter().all(|r| r.shared), "{done:?}");
        let new = done.agents[0].to;

        // Both running sessions of the split machine keep working, on its new agent and
        // the same local project.
        for (session, key) in [(b.session.id, "local/Mac/web"), (b_git.session.id, KEY)] {
            let next = env
                .call(second, key, Some(FOLDER), "Mac", "claude-code", session)
                .await
                .expect("the running session keeps working");
            assert_eq!(next.agent.id, new, "{key}");
            assert_eq!(next.project.as_ref().unwrap().id, local.id, "{key}");
        }
        // After a restart the new name finds the same local project.
        let fresh = env
            .session_in(
                second,
                "local/MacMini/web",
                Some(FOLDER),
                "MacMini",
                "claude-code",
            )
            .await;
        assert_eq!(fresh.project.as_ref().unwrap().id, local.id);
        assert_eq!(fresh.agent.id, new);
        // The first Mac keeps the project and its agent.
        let other = env
            .call(
                first,
                "local/Mac/web",
                Some(FOLDER),
                "Mac",
                "claude-code",
                a.session.id,
            )
            .await
            .unwrap();
        assert_eq!(other.agent.id, a.agent.id);
        assert_eq!(other.project.as_ref().unwrap().id, local.id);
        assert_eq!(
            env.store
                .get_project(local.id)
                .await
                .unwrap()
                .unwrap()
                .local_host
                .as_deref(),
            Some("Mac")
        );
    }
);

store_matrix!(
    rename_after_a_relogin_moves_the_whole_machine,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let old = common::token(&*env.store).await;
        // Bridges on the old token, in two projects.
        let web = env.session(old, KEY, "Mac", "claude-code").await;
        let api = env
            .session(old, "github.com/acme/api", "Mac", "codex")
            .await;
        // A re-login (it presented `old`), and a rename before any harness restarts.
        let new = common::token(&*env.store).await;
        env.store
            .replace_token(old, &format!("test-hash-{new}"))
            .await
            .unwrap();
        let (_, done) = env.hosts.rename(new, "MacMini").await.unwrap();
        assert_eq!(done.agents.len(), 2, "{done:?}");
        assert!(done.agents.iter().all(|r| !r.shared));
        for r in [&web, &api] {
            let now = env.store.get_agent(r.agent.id).await.unwrap().unwrap();
            assert_eq!(now.host, "MacMini");
            // The old token's running bridge keeps working under the old name.
            let next = env
                .call(
                    old,
                    &r.project.as_ref().unwrap().key,
                    None,
                    "Mac",
                    &r.agent.harness,
                    r.session.id,
                )
                .await
                .expect("the old token's session keeps working");
            assert_eq!(next.agent.id, now.id);
        }
    }
);

store_matrix!(
    delegations_follow_the_rename,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        // A fold: every delegation of the agent moves.
        let mine = common::token(&*env.store).await;
        let a = env.session(mine, KEY, "Mac", "claude-code").await;
        let d1 = env.delegate(&a, "c1").await;
        let (_, done) = env.hosts.rename(mine, "MacMini").await.unwrap();
        assert_eq!(env.delegations_of(done.agents[0].to).await, vec![d1]);

        // A split: only the moved sessions' delegations move.
        let first = common::token(&*env.store).await;
        let second = common::token(&*env.store).await;
        let x = env.session(first, KEY, "Mac", "codex").await;
        env.clock.advance(Duration::seconds(5));
        let y = env.session(second, KEY, "Mac", "codex").await;
        let dx = env.delegate(&x, "cx").await;
        let dy = env.delegate(&y, "cy").await;
        env.clock.advance(Duration::seconds(5));
        env.store
            .touch_heartbeat(x.session.id, env.clock.now())
            .await
            .unwrap();
        let (_, split) = env.hosts.rename(second, "build-02").await.unwrap();
        assert!(split.agents[0].shared);
        assert_eq!(env.delegations_of(split.agents[0].to).await, vec![dy]);
        assert_eq!(env.delegations_of(x.agent.id).await, vec![dx]);
    }
);

// ------------------------------------------------- chained renames, table-driven

const WEB_FOLDER: &str = "1111111111111111";
const API_FOLDER: &str = "2222222222222222";
const API_GIT: &str = "github.com/acme/api";

/// Where a session works: a plain local folder, a git project, or a local folder that later
/// gained a git remote nobody adopted.
#[derive(Clone, Copy, Debug)]
enum Place {
    LocalFolder,
    Git,
    UnadoptedRemote,
}

const PLACES: [Place; 3] = [Place::LocalFolder, Place::Git, Place::UnadoptedRemote];

impl Place {
    /// The project key and folder a bridge on host `host` sends for this place.
    fn headers(self, host: &str) -> (String, Option<&'static str>) {
        match self {
            Place::LocalFolder => (format!("local/{host}/web"), Some(WEB_FOLDER)),
            Place::Git => (KEY.to_string(), None),
            Place::UnadoptedRemote => (API_GIT.to_string(), Some(API_FOLDER)),
        }
    }
}

/// One running session: who it is, the headers its bridge keeps sending, and where it must
/// keep resolving.
struct Running {
    token: TokenId,
    place: Place,
    header_host: String,
    session: SessionId,
    project: axle::domain::ProjectId,
}

impl Env {
    /// A session of `token` at `place` with host header `host`.
    async fn at(&self, token: TokenId, place: Place, host: &str) -> (Resolved, Running) {
        if let Place::UnadoptedRemote = place {
            // The folder starts without a remote: its local project exists first.
            self.session_in(
                token,
                &format!("local/{host}/api"),
                Some(API_FOLDER),
                host,
                "claude-code",
            )
            .await;
        }
        let (key, folder) = place.headers(host);
        let r = self
            .session_in(token, &key, folder, host, "claude-code")
            .await;
        let running = Running {
            token,
            place,
            header_host: host.to_string(),
            session: r.session.id,
            project: r.project.as_ref().unwrap().id,
        };
        (r, running)
    }

    /// The next tool call of `run`, with its bridge's original headers.
    async fn again(&self, run: &Running) -> Resolved {
        let (key, folder) = run.place.headers(&run.header_host);
        self.call(
            run.token,
            &key,
            folder,
            &run.header_host,
            "claude-code",
            run.session,
        )
        .await
        .unwrap_or_else(|e| {
            panic!(
                "{:?} session started as {} stopped resolving: {e}",
                run.place, run.header_host
            )
        })
    }
}

/// A rename sequence: the machine starts as `A`; `shared` adds a second machine also called
/// `A` that shares its agents (so the first step is a split).
struct Sequence {
    name: &'static str,
    steps: &'static [&'static str],
    shared: bool,
}

const SEQUENCES: [Sequence; 5] = [
    Sequence {
        name: "A-B-C",
        steps: &["B", "C"],
        shared: false,
    },
    Sequence {
        name: "A-B-A",
        steps: &["B", "A"],
        shared: false,
    },
    Sequence {
        name: "A-B-C-A",
        steps: &["B", "C", "A"],
        shared: false,
    },
    Sequence {
        name: "split A-B then B-C",
        steps: &["B", "C"],
        shared: true,
    },
    Sequence {
        name: "split A-B-C-D",
        steps: &["B", "C", "D"],
        shared: true,
    },
];

store_matrix!(chained_renames_keep_every_running_session, |store: Arc<
    dyn Store,
>| async move {
    for seq in &SEQUENCES {
        let env = Env::new(store.clone()).await;
        // Fresh names per sequence: the store is shared across them.
        let tag = seq.name.replace(' ', "_");
        let name = |n: &str| format!("{n}-{tag}");
        let machine = common::token(&*env.store).await;
        let mut running: Vec<Running> = Vec::new();
        let mut projects = Vec::new();
        for place in PLACES {
            let (_, run) = env.at(machine, place, &name("A")).await;
            projects.push(run.project);
            running.push(run);
        }
        // The other machine of a split, with sessions after (overlapping) the first's.
        let mut others: Vec<(Running, axle::domain::AgentId)> = Vec::new();
        if seq.shared {
            env.clock.advance(Duration::seconds(5));
            let other = common::token(&*env.store).await;
            for place in PLACES {
                let (r, run) = env.at(other, place, &name("A")).await;
                others.push((run, r.agent.id));
            }
        }
        for (i, step) in seq.steps.iter().enumerate() {
            env.clock.advance(Duration::minutes(1));
            let to = name(step);
            env.hosts
                .rename(machine, &to)
                .await
                .unwrap_or_else(|e| panic!("{}: rename to {to}: {e}", seq.name));
            for (k, place) in PLACES.into_iter().enumerate() {
                // A fresh session under the current name...
                let (fresh, run) = env.at(machine, place, &to).await;
                assert_eq!(fresh.agent.host, to, "{} step {i} {place:?}", seq.name);
                assert_eq!(run.project, projects[k], "{} step {i} {place:?}", seq.name);
                // ...and every earlier running session at this place land on its agent.
                for old in running.iter().filter(|r| r.place as u8 == place as u8) {
                    let next = env.again(old).await;
                    assert_eq!(
                        next.agent.id, fresh.agent.id,
                        "{} step {i}: {place:?} started as {}",
                        seq.name, old.header_host
                    );
                    assert_eq!(next.project.as_ref().unwrap().id, projects[k]);
                }
                running.push(run);
            }
            // The other machine keeps its name, agents and projects.
            for (run, agent) in &others {
                let next = env.again(run).await;
                assert_eq!(
                    next.agent.id, *agent,
                    "{} step {i}: other machine",
                    seq.name
                );
                assert_eq!(next.agent.host, name("A"));
                assert_eq!(next.project.as_ref().unwrap().id, run.project);
            }
        }
    }
});
