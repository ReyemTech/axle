//! Machine names (docs/superpowers/specs/2026-11-29-machine-names-design.md): which token
//! reports which host, the clash check, and renaming a machine's agents with the fold.

use crate::common;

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

store_matrix!(reclaim_releases_a_renamed_reservation, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    // One machine reported "Mac" by mistake and was renamed to "MBP".
    let old = common::token(&*env.store).await;
    let a = env.session(old, KEY, "Mac", "claude-code").await;
    let peer_token = common::token(&*env.store).await;
    let peer = env.session(peer_token, KEY, "build-01", "codex").await;
    env.broadcast(&peer, "before the rename").await;
    let (_, first) = env.hosts.rename(old, "MBP").await.unwrap();
    let mbp = first.agents[0].to;
    let mbp_session = env.session(old, KEY, "MBP", "claude-code").await;
    let inbox_before = env.inbox_bodies(&mbp_session).await;

    // The real Mac cannot take its name: the rename reserved it.
    let new = common::token(&*env.store).await;
    let b = env.session(new, KEY, "Studio", "claude-code").await;
    let Err(HostError::Taken(why)) = env.hosts.rename(new, "Mac").await else {
        panic!("a renamed-away name was taken without --reclaim");
    };
    assert!(why.contains("axl host rename Mac --reclaim"), "{why}");

    // The renamed machine's own reservation is never released for itself.
    let own = env
        .store
        .release_host(old, "Mac", env.clock.now())
        .await
        .unwrap();
    assert!(own.agents.is_empty(), "{own:?}");

    let (name, done, released) = env.hosts.rename_reclaiming(new, "Mac").await.unwrap();
    assert_eq!(name, "Mac");
    assert_eq!(released.agents, vec![a.agent.id]);
    assert_eq!(released.renamed_to, vec!["MBP".to_string()]);
    // This machine's agent moved to "Mac" as its own agent, not into the renamed one.
    assert_eq!(done.agents.len(), 1);
    assert_eq!(done.agents[0].from, b.agent.id);
    let mine = env.store.get_agent(b.agent.id).await.unwrap().unwrap();
    assert_eq!(mine.host, "Mac");
    assert_ne!(mine.id, mbp);
    let fresh = env.session(new, KEY, "Mac", "claude-code").await;
    assert_eq!(fresh.agent.id, mine.id);
    assert!(env.hosts.check("Mac", Some(new)).await.is_ok());

    // History and the fold are unchanged: the old id still resolves to the renamed
    // agent, which keeps its name, sessions and mail.
    let folded = env.store.get_agent(a.agent.id).await.unwrap().unwrap();
    assert_eq!(folded.id, mbp);
    assert_eq!(folded.host, "MBP");
    let s = env.store.get_session(a.session.id).await.unwrap().unwrap();
    assert_eq!(s.agent_id, mbp);
    assert_eq!(env.inbox_bodies(&mbp_session).await, inbox_before);
    // The renamed machine's still-running bridge (old name) keeps landing on its agent.
    let stale = env.session(old, KEY, "Mac", "claude-code").await;
    assert_eq!(stale.agent.id, mbp);
    // Nothing reserves "Mac" for the renamed machine any more.
    let uses = env
        .store
        .host_uses(env.clock.now() - HOST_RECENT)
        .await
        .unwrap();
    assert!(
        !uses.iter().any(|u| u.host == "Mac" && u.token == old),
        "{uses:?}"
    );
});

store_matrix!(
    reclaim_releases_local_projects_in_the_same_folder,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        // The renamed machine had a local project in a folder that, on the reclaiming
        // machine, has the same path (so the same folder hash).
        let old = common::token(&*env.store).await;
        let a = env
            .session_in(old, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        let theirs = a.project.clone().unwrap().id;
        env.hosts.rename(old, "MBP").await.unwrap();
        let new = common::token(&*env.store).await;
        let b = env
            .session_in(
                new,
                "local/Studio/web",
                Some(FOLDER),
                "Studio",
                "claude-code",
            )
            .await;
        let mine = b.project.clone().unwrap().id;
        assert_ne!(mine, theirs);

        let (_, _, released) = env.hosts.rename_reclaiming(new, "Mac").await.unwrap();
        assert_eq!(released.projects, vec![theirs]);

        // This machine, restarted under its new name, finds its own project, not theirs.
        let fresh = env
            .session_in(new, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        assert_eq!(fresh.project.as_ref().unwrap().id, mine);
        let me = env.store.get_agent(b.agent.id).await.unwrap().unwrap();
        assert_eq!(fresh.agent.id, me.id);
        assert_eq!(me.host, "Mac");
        assert_eq!(
            env.store
                .find_local_project("Mac", FOLDER)
                .await
                .unwrap()
                .map(|p| p.id),
            Some(mine)
        );

        // The renamed machine keeps its project and agent: a bridge still on the old name,
        // and one restarted under the new name.
        let stale = env
            .session_in(old, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        assert_eq!(stale.project.as_ref().unwrap().id, theirs);
        let renamed = env.store.get_agent(a.agent.id).await.unwrap().unwrap();
        assert_eq!(stale.agent.id, renamed.id);
        let restarted = env
            .session_in(old, "local/MBP/web", Some(FOLDER), "MBP", "claude-code")
            .await;
        assert_eq!(restarted.project.as_ref().unwrap().id, theirs);
        // Its project keeps its id and key.
        let p = env.store.get_project(theirs).await.unwrap().unwrap();
        assert_eq!(p.key, a.project.as_ref().unwrap().key);
    }
);

store_matrix!(reclaim_keeps_an_adopted_project_reachable, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    // The renamed machine's local project was adopted into a git project: only a folder
    // alias under the old name still leads its cached local key there.
    let old = common::token(&*env.store).await;
    let a = env
        .session_in(old, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
        .await;
    let local = a.project.clone().unwrap().id;
    env.session_in(old, KEY, Some(FOLDER), "Mac", "claude-code")
        .await;
    let adopted = match env
        .store
        .adopt_project(local, "web", env.clock.now())
        .await
        .unwrap()
    {
        axle::domain::Adoption::Renamed(p) | axle::domain::Adoption::Merged(p) => p.id,
    };
    env.hosts.rename(old, "MBP").await.unwrap();
    let renamed = env.store.get_agent(a.agent.id).await.unwrap().unwrap().id;

    let new = common::token(&*env.store).await;
    let b = env
        .session_in(
            new,
            "local/Studio/web",
            Some(FOLDER),
            "Studio",
            "claude-code",
        )
        .await;
    let mine = b.project.clone().unwrap().id;
    env.hosts.rename_reclaiming(new, "Mac").await.unwrap();

    // The renamed machine's still-running bridge (old name, cached local key) keeps its
    // session, agent and adopted project.
    let stale = env
        .call(
            old,
            "local/Mac/web",
            Some(FOLDER),
            "Mac",
            "claude-code",
            a.session.id,
        )
        .await
        .expect("the running session keeps working");
    assert_eq!(stale.project.as_ref().unwrap().id, adopted);
    assert_eq!(stale.agent.id, renamed);
    // After a restart under the new name, with the git key or the cached local key.
    for key in [KEY, "local/MBP/web"] {
        let restarted = env
            .session_in(old, key, Some(FOLDER), "MBP", "claude-code")
            .await;
        assert_eq!(restarted.project.as_ref().unwrap().id, adopted, "{key}");
        assert_eq!(restarted.agent.id, renamed, "{key}");
    }
    // The reclaiming machine in the same folder gets its own project.
    let fresh = env
        .session_in(new, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
        .await;
    assert_eq!(fresh.project.as_ref().unwrap().id, mine);
});

store_matrix!(
    repeated_reclaims_keep_giving_a_folder_its_own_project,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        // Machine after machine is "Mac" in the same folder, then is renamed away, and the
        // next one reclaims "Mac": every retired project keeps its key, and each new
        // machine still registers with a project of its own.
        let mut projects = Vec::new();
        let mut previous: Option<TokenId> = None;
        for n in 1..=4 {
            let token = common::token(&*env.store).await;
            if previous.is_some() {
                env.hosts.rename_reclaiming(token, "Mac").await.unwrap();
            }
            let r = env
                .session_in(token, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
                .await;
            let p = r.project.clone().unwrap();
            assert!(
                !projects.iter().any(|(id, _)| *id == p.id),
                "machine {n} landed in an earlier machine's project"
            );
            projects.push((p.id, p.key));
            env.hosts.rename(token, &format!("M{n}")).await.unwrap();
            previous = Some(token);
        }
        // The historical projects are untouched: same ids and keys.
        for (id, key) in &projects {
            let p = env.store.get_project(*id).await.unwrap().unwrap();
            assert_eq!(&p.key, key);
        }
        let keys: Vec<&str> = projects.iter().map(|(_, k)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "local/Mac/web",
                "local/Mac/web-012345",
                "local/Mac/web-012345-2",
                "local/Mac/web-012345-3",
            ]
        );
    }
);

store_matrix!(
    a_stale_bridge_is_not_sent_into_another_machines_project_under_the_new_name,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        // A machine called "MBP" had a local project at this path; its token is revoked.
        let gone = common::token(&*env.store).await;
        let theirs = env
            .session_in(gone, "local/MBP/web", Some(FOLDER), "MBP", "claude-code")
            .await
            .project
            .unwrap()
            .id;
        env.store.revoke_token(gone, env.clock.now()).await.unwrap();
        // "Mac", with its own project at the same path, is renamed to "MBP": the rename adds no
        // folder alias, since (MBP, folder) is taken.
        let mac = common::token(&*env.store).await;
        let a = env
            .session_in(mac, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        let mine = a.project.clone().unwrap().id;
        assert_ne!(mine, theirs);
        env.hosts.rename(mac, "MBP").await.unwrap();
        let renamed = env.store.get_agent(a.agent.id).await.unwrap().unwrap().id;

        // Mac's running bridge (old name) keeps its session, agent and own project.
        let stale = env
            .call(
                mac,
                "local/Mac/web",
                Some(FOLDER),
                "Mac",
                "claude-code",
                a.session.id,
            )
            .await
            .expect("the running session keeps working");
        assert_eq!(stale.project.as_ref().unwrap().id, mine);
        assert_eq!(stale.agent.id, renamed);
        // A new session of that bridge too.
        let again = env
            .session_in(mac, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        assert_eq!(again.project.as_ref().unwrap().id, mine);
    }
);

store_matrix!(
    reclaim_is_refused_when_the_renamed_machine_would_lose_its_project,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        // A revoked machine called "MBP" left a local project at this path.
        let gone = common::token(&*env.store).await;
        let theirs = env
            .session_in(gone, "local/MBP/web", Some(FOLDER), "MBP", "claude-code")
            .await
            .project
            .unwrap()
            .id;
        env.store.revoke_token(gone, env.clock.now()).await.unwrap();
        // "Mac" is renamed to "MBP" with its own project at the same path: no folder alias
        // under "MBP" can lead to it, so only "Mac" does.
        let mac = common::token(&*env.store).await;
        let a = env
            .session_in(mac, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
            .await;
        let mine = a.project.clone().unwrap().id;
        env.hosts.rename(mac, "MBP").await.unwrap();
        let renamed = env.store.get_agent(a.agent.id).await.unwrap().unwrap().id;

        // A third machine reclaims "Mac": refused, naming the machine and the project.
        let third = common::token(&*env.store).await;
        let t = env.session(third, KEY, "Studio", "claude-code").await;
        let Err(HostError::Unreachable(why)) = env.hosts.rename_reclaiming(third, "Mac").await
        else {
            panic!("the reclaim cut the renamed machine off its project");
        };
        assert!(why.contains("project local/Mac/web"), "{why}");
        assert!(why.contains("machine test"), "{why}");
        assert!(why.contains("nothing was changed"), "{why}");

        // Nothing moved: the reservation, the project's route, the agents and the bridge.
        let uses = env
            .store
            .host_uses(env.clock.now() - HOST_RECENT)
            .await
            .unwrap();
        assert!(
            uses.iter()
                .any(|u| u.host == "Mac" && u.token == mac && u.renamed_from),
            "{uses:?}"
        );
        assert_eq!(
            env.store
                .find_local_project("Mac", FOLDER)
                .await
                .unwrap()
                .map(|p| p.id),
            Some(mine)
        );
        assert_eq!(
            env.store
                .find_local_project("MBP", FOLDER)
                .await
                .unwrap()
                .map(|p| p.id),
            Some(theirs)
        );
        let me = env.store.get_agent(t.agent.id).await.unwrap().unwrap();
        assert_eq!(me.host, "Studio");
        let stale = env
            .call(
                mac,
                "local/Mac/web",
                Some(FOLDER),
                "Mac",
                "claude-code",
                a.session.id,
            )
            .await
            .expect("the running session keeps working");
        assert_eq!(stale.project.as_ref().unwrap().id, mine);
        assert_eq!(stale.agent.id, renamed);

        // Once that machine's token is revoked, nothing depends on the route: it goes ahead.
        env.store.revoke_token(mac, env.clock.now()).await.unwrap();
        let (_, _, released) = env.hosts.rename_reclaiming(third, "Mac").await.unwrap();
        assert_eq!(released.projects, vec![mine]);
        assert!(released.blocked.is_none());
    }
);

store_matrix!(reclaim_does_not_release_a_name_in_use, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let mine = common::token(&*env.store).await;
    let a = env.session(mine, KEY, "Studio", "claude-code").await;
    // "Mac" is both a renamed-away name and in use by a third machine.
    let renamed = common::token(&*env.store).await;
    let r = env.session(renamed, KEY, "Mac", "claude-code").await;
    env.hosts.rename(renamed, "MBP").await.unwrap();
    let user = common::token(&*env.store).await;
    env.session(user, KEY, "Mac", "codex").await;

    let Err(HostError::Taken(why)) = env.hosts.rename_reclaiming(mine, "Mac").await else {
        panic!("--reclaim took a name another machine uses");
    };
    assert!(why.contains("another machine already uses"), "{why}");
    // Nothing was released or moved.
    let uses = env
        .store
        .host_uses(env.clock.now() - HOST_RECENT)
        .await
        .unwrap();
    assert!(
        uses.iter()
            .any(|u| u.host == "Mac" && u.token == renamed && u.renamed_from),
        "{uses:?}"
    );
    let folded = env.store.get_agent(r.agent.id).await.unwrap().unwrap();
    assert_eq!(folded.host, "MBP");
    let me = env.store.get_agent(a.agent.id).await.unwrap().unwrap();
    assert_eq!(me.host, "Studio");

    // A plain active clash, with no reservation at all, is refused the same way.
    env.session(user, KEY, "build-01", "codex").await;
    assert!(matches!(
        env.hosts.rename_reclaiming(mine, "build-01").await,
        Err(HostError::Taken(_))
    ));
    // A free name needs nothing released.
    let (_, _, released) = env.hosts.rename_reclaiming(mine, "Studio2").await.unwrap();
    assert!(released.agents.is_empty());
});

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

impl Env {
    /// A requested session handoff of `by`'s session; its id.
    async fn handoff(&self, by: &Resolved) -> axle::domain::HandoffId {
        self.store
            .create_handoff(&axle::store::NewHandoff {
                session: by.session.id,
                agent: by.agent.id,
                project: by.project.as_ref().unwrap().id,
                trigger: axle::domain::HandoffTrigger::Human,
                by: axle::domain::HandoffBy::Human,
                origin: None,
                task: None,
                context_percent: None,
                detail: None,
                now: self.clock.now(),
            })
            .await
            .unwrap()
            .unwrap()
            .id
    }

    async fn handoffs_of(&self, agent: axle::domain::AgentId) -> Vec<axle::domain::HandoffId> {
        self.store
            .list_handoffs(&axle::store::HandoffQuery {
                agent: Some(agent),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect()
    }

    async fn handoff_agent(&self, id: axle::domain::HandoffId) -> axle::domain::AgentId {
        self.store.get_handoff(id).await.unwrap().unwrap().agent_id
    }
}

store_matrix!(
    handoffs_follow_the_rename,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        // A fold: every handoff of the agent moves, and reads by the old id still find it.
        let mine = common::token(&*env.store).await;
        let a = env.session(mine, KEY, "Mac", "claude-code").await;
        let h1 = env.handoff(&a).await;
        let (_, done) = env.hosts.rename(mine, "MacMini").await.unwrap();
        let to = done.agents[0].to;
        assert_eq!(env.handoff_agent(h1).await, to);
        assert_eq!(env.handoffs_of(to).await, vec![h1]);
        assert_eq!(env.handoffs_of(a.agent.id).await, vec![h1]);

        // A split: only the moved sessions' handoffs move.
        let first = common::token(&*env.store).await;
        let second = common::token(&*env.store).await;
        let x = env.session(first, KEY, "Mac", "codex").await;
        env.clock.advance(Duration::seconds(5));
        let y = env.session(second, KEY, "Mac", "codex").await;
        let hx = env.handoff(&x).await;
        let hy = env.handoff(&y).await;
        env.clock.advance(Duration::seconds(5));
        env.store
            .touch_heartbeat(x.session.id, env.clock.now())
            .await
            .unwrap();
        let (_, split) = env.hosts.rename(second, "build-02").await.unwrap();
        assert!(split.agents[0].shared);
        assert_eq!(env.handoff_agent(hy).await, split.agents[0].to);
        assert_eq!(env.handoff_agent(hx).await, x.agent.id);
        assert_eq!(env.handoffs_of(split.agents[0].to).await, vec![hy]);
    }
);

// ------------------------------------------------- chained renames, table-driven

const WEB_FOLDER: &str = "1111111111111111";
const API_FOLDER: &str = "2222222222222222";
const APP_FOLDER: &str = "3333333333333333";

/// Where a session works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// A folder without a git remote.
    LocalFolder,
    /// A git project.
    Git,
    /// A local folder that later gained a git remote: adopted only by a `Step::Adopt`.
    UnadoptedRemote,
    /// A local folder whose remote was adopted after its first bridge started.
    Adopted,
}

const PLACES: [Place; 4] = [
    Place::LocalFolder,
    Place::Git,
    Place::UnadoptedRemote,
    Place::Adopted,
];

#[derive(Clone, Copy, Debug)]
enum Step {
    Rename(&'static str),
    /// The owner adopts the `UnadoptedRemote` folder's git remote.
    Adopt,
}

/// One running session: who it is, the headers its bridge keeps sending, and the place
/// whose agent and project it must keep resolving to.
struct Running {
    token: TokenId,
    place: Place,
    key: String,
    folder: Option<&'static str>,
    header_host: String,
    session: SessionId,
}

/// Names unique to one sequence (the store is shared across them).
struct Names(String);

impl Names {
    fn host(&self, n: &str) -> String {
        format!("{n}-{}", self.0)
    }
    fn git(&self, place: Place) -> String {
        let repo = match place {
            Place::Git => "web",
            Place::UnadoptedRemote => "api",
            _ => "app",
        };
        format!("github.com/acme/{repo}-{}", self.0)
    }
}

impl Env {
    /// The sessions a bridge on host `host` opens at `place` (one, or two for a folder that
    /// gained a remote: its local-key session and its git-key one), all kept as running.
    async fn open(
        &self,
        names: &Names,
        token: TokenId,
        place: Place,
        host: &str,
        adopted: bool,
    ) -> Vec<(Resolved, Running)> {
        let local = |dir: &str| format!("local/{host}/{dir}");
        let headers: Vec<(String, Option<&'static str>)> = match place {
            Place::LocalFolder => vec![(local("web"), Some(WEB_FOLDER))],
            Place::Git => vec![(names.git(place), None)],
            Place::UnadoptedRemote if adopted => vec![(names.git(place), Some(API_FOLDER))],
            Place::UnadoptedRemote => vec![
                (local("api"), Some(API_FOLDER)),
                (names.git(place), Some(API_FOLDER)),
            ],
            // Once adopted, a new bridge sees the remote.
            Place::Adopted => vec![(names.git(place), Some(APP_FOLDER))],
        };
        let mut out = Vec::new();
        for (key, folder) in headers {
            let r = self
                .session_in(token, &key, folder, host, "claude-code")
                .await;
            let run = Running {
                token,
                place,
                key,
                folder,
                header_host: host.to_string(),
                session: r.session.id,
            };
            out.push((r, run));
        }
        out
    }

    /// The `Adopted` place before any rename: a bridge starts in a folder without a remote,
    /// the folder gains one, and the owner adopts it while that bridge keeps running.
    async fn adopted_place(
        &self,
        names: &Names,
        tokens: &[TokenId],
        host: &str,
    ) -> Vec<(Resolved, Running)> {
        let key = format!("local/{host}/app");
        let mut out = Vec::new();
        for token in tokens {
            let r = self
                .session_in(*token, &key, Some(APP_FOLDER), host, "claude-code")
                .await;
            let run = Running {
                token: *token,
                place: Place::Adopted,
                key: key.clone(),
                folder: Some(APP_FOLDER),
                header_host: host.to_string(),
                session: r.session.id,
            };
            out.push((r, run));
        }
        let local = out[0].0.project.as_ref().unwrap().id;
        self.session_in(
            tokens[0],
            &names.git(Place::Adopted),
            Some(APP_FOLDER),
            host,
            "claude-code",
        )
        .await;
        IdentityService::adopt(&*self.store, &*self.clock, local)
            .await
            .unwrap();
        out
    }

    /// The next tool call of `run`, with its bridge's original headers.
    async fn again(&self, run: &Running) -> Resolved {
        self.call(
            run.token,
            &run.key,
            run.folder,
            &run.header_host,
            "claude-code",
            run.session,
        )
        .await
        .unwrap_or_else(|e| {
            panic!(
                "{:?} session started as {} ({}) stopped resolving: {e}",
                run.place, run.header_host, run.key
            )
        })
    }
}

/// A sequence from `A`; `shared` adds a second machine also called `A` that shares the
/// first's agents, so the first rename is a split.
struct Sequence {
    name: &'static str,
    steps: &'static [Step],
    shared: bool,
}

const SEQUENCES: [Sequence; 6] = [
    Sequence {
        name: "abc",
        steps: &[Step::Rename("B"), Step::Rename("C")],
        shared: false,
    },
    Sequence {
        name: "aba",
        steps: &[Step::Rename("B"), Step::Rename("A")],
        shared: false,
    },
    Sequence {
        name: "abca",
        steps: &[Step::Rename("B"), Step::Rename("C"), Step::Rename("A")],
        shared: false,
    },
    Sequence {
        name: "rename-adopt-rename",
        steps: &[Step::Rename("B"), Step::Adopt, Step::Rename("C")],
        shared: false,
    },
    Sequence {
        name: "split-then-bc",
        steps: &[Step::Rename("B"), Step::Rename("C")],
        shared: true,
    },
    Sequence {
        name: "split-adopt-c-d",
        steps: &[
            Step::Rename("B"),
            Step::Adopt,
            Step::Rename("C"),
            Step::Rename("D"),
        ],
        shared: true,
    },
];

store_matrix!(chained_renames_keep_every_running_session, |store: Arc<
    dyn Store,
>| async move {
    for seq in &SEQUENCES {
        let env = Env::new(store.clone()).await;
        let names = Names(seq.name.to_string());
        let a = names.host("A");
        let machine = common::token(&*env.store).await;
        let other = common::token(&*env.store).await;
        let mut tokens = vec![machine];
        if seq.shared {
            tokens.push(other);
        }
        // Every place's project, and each machine's agent there.
        let mut project: Vec<axle::domain::ProjectId> = Vec::new();
        let mut running: Vec<Running> = Vec::new();
        let mut others: Vec<(Running, axle::domain::AgentId)> = Vec::new();
        let adopted = env.adopted_place(&names, &tokens, &a).await;
        for place in PLACES {
            let opened = if place == Place::Adopted {
                // Re-resolve after the adoption to learn the project it moved to.
                let mut v = Vec::new();
                for (_, run) in &adopted {
                    let now = env.again(run).await;
                    v.push((
                        now,
                        Running {
                            token: run.token,
                            place: run.place,
                            key: run.key.clone(),
                            folder: run.folder,
                            header_host: run.header_host.clone(),
                            session: run.session,
                        },
                    ));
                }
                v
            } else {
                let mut v = env.open(&names, machine, place, &a, false).await;
                if seq.shared {
                    // The other machine's sessions start after (and overlap) these.
                    env.clock.advance(Duration::seconds(5));
                    v.extend(env.open(&names, other, place, &a, false).await);
                }
                v
            };
            project.push(opened[0].0.project.as_ref().unwrap().id);
            for (r, run) in opened {
                if run.token == machine {
                    running.push(run);
                } else {
                    others.push((run, r.agent.id));
                }
            }
        }
        let mut adopted_remote = false;
        let mut current = a.clone();
        for (i, step) in seq.steps.iter().enumerate() {
            env.clock.advance(Duration::minutes(1));
            let ctx = format!("{} step {i} {step:?}", seq.name);
            match step {
                Step::Rename(n) => {
                    current = names.host(n);
                    env.hosts
                        .rename(machine, &current)
                        .await
                        .unwrap_or_else(|e| panic!("{ctx}: {e}"));
                }
                Step::Adopt => {
                    let k = PLACES
                        .iter()
                        .position(|p| *p == Place::UnadoptedRemote)
                        .unwrap();
                    let out = IdentityService::adopt(&*env.store, &*env.clock, project[k])
                        .await
                        .unwrap_or_else(|e| panic!("{ctx}: {e}"));
                    let moved = match out {
                        axle::domain::Adoption::Renamed(p) | axle::domain::Adoption::Merged(p) => {
                            p.id
                        }
                    };
                    project[k] = moved;
                    adopted_remote = true;
                }
            }
            for (k, place) in PLACES.into_iter().enumerate() {
                // Fresh sessions under the current name...
                let fresh = env
                    .open(
                        &names,
                        machine,
                        place,
                        &current,
                        adopted_remote || place == Place::Adopted,
                    )
                    .await;
                let agent = fresh[0].0.agent.id;
                for (r, _) in &fresh {
                    assert_eq!(r.agent.host, current, "{ctx} {place:?} fresh");
                    assert_eq!(r.agent.id, agent, "{ctx} {place:?} fresh");
                    assert_eq!(
                        r.project.as_ref().unwrap().id,
                        project[k],
                        "{ctx} {place:?} fresh"
                    );
                }
                // ...and every earlier running session there land on its agent and project.
                for old in running.iter().filter(|r| r.place == place) {
                    let next = env.again(old).await;
                    assert_eq!(
                        next.agent.id, agent,
                        "{ctx}: {place:?} started as {} ({})",
                        old.header_host, old.key
                    );
                    assert_eq!(
                        next.project.as_ref().unwrap().id,
                        project[k],
                        "{ctx}: {place:?} started as {} ({})",
                        old.header_host,
                        old.key
                    );
                }
                running.extend(fresh.into_iter().map(|(_, run)| run));
            }
            // The other machine keeps its name, its agents and the same projects.
            for (run, agent) in &others {
                let next = env.again(run).await;
                assert_eq!(
                    next.agent.id, *agent,
                    "{ctx}: other machine {:?}",
                    run.place
                );
                assert_eq!(next.agent.host, a);
                let k = PLACES.iter().position(|p| *p == run.place).unwrap();
                assert_eq!(next.project.as_ref().unwrap().id, project[k]);
            }
        }
    }
});

// The live shape of axl-d5362adf: "MacMini" is folded into the agent "MBP", which has
// sessions of this machine (`mine`) and of the machine that was renamed (`peer`). The name
// is that other machine's reservation, so `--reclaim` releases it; the other machine keeps
// its agent and its old name's route.
store_matrix!(
    reclaim_releases_a_reservation_on_a_shared_agent,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let peer = common::token(&*env.store).await;
        let p = env.session(peer, KEY, "MacMini", "claude-code").await;
        let (_, first) = env.hosts.rename(peer, "MBP").await.unwrap();
        let mbp = first.agents[0].to;
        // This machine works on the same agent "MBP".
        let mine = common::token(&*env.store).await;
        env.clock.advance(Duration::seconds(5));
        let m = env.session(mine, KEY, "MBP", "claude-code").await;
        assert_eq!(m.agent.id, mbp);
        // The other machine's bridge (still sending the old name) is live too.
        env.clock.advance(Duration::seconds(5));
        let again = env
            .call(peer, KEY, None, "MacMini", "claude-code", p.session.id)
            .await
            .unwrap();
        assert_eq!(again.agent.id, mbp);
        env.store
            .touch_heartbeat(p.session.id, env.clock.now())
            .await
            .unwrap();

        let (name, done, released) = env.hosts.rename_reclaiming(mine, "MacMini").await.unwrap();
        assert_eq!(name, "MacMini");
        assert_eq!(released.agents, vec![p.agent.id]);
        assert_eq!(released.renamed_to, vec!["MBP".to_string()]);
        assert_eq!(done.agents.len(), 1, "{done:?}");
        assert_eq!(done.agents[0].from, mbp);
        assert!(done.agents[0].shared, "{done:?}");
        let ours = done.agents[0].to;
        assert_ne!(ours, mbp);
        assert_eq!(
            env.store.get_agent(ours).await.unwrap().unwrap().host,
            "MacMini"
        );
        let s = env.store.get_session(m.session.id).await.unwrap().unwrap();
        assert_eq!(s.agent_id, ours);
        let fresh = env.session(mine, KEY, "MacMini", "claude-code").await;
        assert_eq!(fresh.agent.id, ours);
        assert!(env.hosts.check("MacMini", Some(mine)).await.is_ok());

        // The other machine keeps its agent, its sessions and its old name's route.
        let theirs = env.store.get_agent(mbp).await.unwrap().unwrap();
        assert_eq!(theirs.host, "MBP");
        assert_eq!(theirs.id, mbp);
        assert_eq!(
            env.store.get_agent(p.agent.id).await.unwrap().unwrap().id,
            mbp
        );
        let s = env.store.get_session(p.session.id).await.unwrap().unwrap();
        assert_eq!(s.agent_id, mbp);
        let stale = env
            .call(peer, KEY, None, "MacMini", "claude-code", p.session.id)
            .await
            .expect("the other machine's running bridge keeps working");
        assert_eq!(stale.agent.id, mbp);
        let restarted = env.session(peer, KEY, "MBP", "claude-code").await;
        assert_eq!(restarted.agent.id, mbp);
    }
);

// As above, with this machine's sessions on the shared agent under a token it has since
// replaced (a re-login): the whole token family is this machine.
store_matrix!(reclaim_on_a_shared_agent_after_a_relogin, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let peer = common::token(&*env.store).await;
    let p = env.session(peer, KEY, "MacMini", "claude-code").await;
    let (_, first) = env.hosts.rename(peer, "MBP").await.unwrap();
    let mbp = first.agents[0].to;
    let old = common::token(&*env.store).await;
    env.clock.advance(Duration::seconds(5));
    let m = env.session(old, KEY, "MBP", "claude-code").await;
    assert_eq!(m.agent.id, mbp);
    let new = common::token(&*env.store).await;
    env.store
        .replace_token(old, &format!("test-hash-{new}"))
        .await
        .unwrap();
    env.clock.advance(Duration::seconds(5));
    env.call(peer, KEY, None, "MacMini", "claude-code", p.session.id)
        .await
        .unwrap();
    env.store
        .touch_heartbeat(p.session.id, env.clock.now())
        .await
        .unwrap();

    let (_, done, released) = env.hosts.rename_reclaiming(new, "MacMini").await.unwrap();
    assert_eq!(released.agents, vec![p.agent.id]);
    assert_eq!(done.agents.len(), 1, "{done:?}");
    assert!(done.agents[0].shared);
    let s = env.store.get_session(m.session.id).await.unwrap().unwrap();
    assert_eq!(s.agent_id, done.agents[0].to);
    assert_eq!(env.store.get_agent(mbp).await.unwrap().unwrap().host, "MBP");
    assert!(env.hosts.check("MacMini", Some(old)).await.is_ok());
});

// A name only this machine renamed away from stays its own: a reclaim releases nothing for
// it, it is no clash for this machine, and renaming back revives the original agent.
store_matrix!(
    reclaim_keeps_this_machines_own_renamed_away_name,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let old = common::token(&*env.store).await;
        let a = env.session(old, KEY, "MacMini", "claude-code").await;
        let new = common::token(&*env.store).await;
        env.store
            .replace_token(old, &format!("test-hash-{new}"))
            .await
            .unwrap();
        env.hosts.rename(new, "MBP").await.unwrap();
        // Another machine still cannot take it.
        let other = common::token(&*env.store).await;
        assert!(matches!(
            env.hosts.check("MacMini", Some(other)).await,
            Err(HostError::Taken(_))
        ));
        let own = env
            .store
            .release_host(new, "MacMini", env.clock.now())
            .await
            .unwrap();
        assert!(own.agents.is_empty(), "{own:?}");
        assert!(env.hosts.check("MacMini", Some(new)).await.is_ok());
        let (_, back, released) = env.hosts.rename_reclaiming(new, "MacMini").await.unwrap();
        assert!(released.agents.is_empty(), "{released:?}");
        assert_eq!(back.agents.len(), 1);
        assert_eq!(back.agents[0].to, a.agent.id, "the original row came back");
        let again = env.session(new, KEY, "MacMini", "claude-code").await;
        assert_eq!(again.agent.id, a.agent.id);
    }
);

// A local route registered under a token the machine has since replaced is still the
// machine's route (axl-30e14dae).
store_matrix!(local_route_is_mine_across_a_relogin, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let old = common::token(&*env.store).await;
    env.session_in(old, "local/Mac/web", Some(FOLDER), "Mac", "claude-code")
        .await;
    let new = common::token(&*env.store).await;
    env.store
        .replace_token(old, &format!("test-hash-{new}"))
        .await
        .unwrap();
    assert!(
        env.store
            .local_route_is_mine("Mac", FOLDER, old)
            .await
            .unwrap()
    );
    assert!(
        env.store
            .local_route_is_mine("Mac", FOLDER, new)
            .await
            .unwrap()
    );
    let other = common::token(&*env.store).await;
    assert!(
        !env.store
            .local_route_is_mine("Mac", FOLDER, other)
            .await
            .unwrap()
    );
});

// The other way to reach the same shape: this machine was renamed into the agent of a
// machine that had gone quiet (its name was free), and then wants its old name back.
store_matrix!(
    reclaim_after_renaming_into_an_idle_machines_agent,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let idle = common::token(&*env.store).await;
        env.session(idle, KEY, "MBP", "claude-code").await;
        env.clock.advance(HOST_RECENT + Duration::days(1));
        let mine = common::token(&*env.store).await;
        env.session(mine, KEY, "MacMini", "claude-code").await;
        env.hosts.rename(mine, "MBP").await.unwrap();
        let Err(HostError::Taken(why)) = env.hosts.rename(mine, "MacMini").await else {
            panic!("the other machine's sessions on the agent hold the name");
        };
        assert!(why.contains("--reclaim"), "{why}");
        let (name, done, released) = env.hosts.rename_reclaiming(mine, "MacMini").await.unwrap();
        assert_eq!(name, "MacMini");
        assert_eq!(released.renamed_to, vec!["MBP".to_string()]);
        assert_eq!(done.agents.len(), 1, "{done:?}");
        let fresh = env.session(mine, KEY, "MacMini", "claude-code").await;
        assert_eq!(fresh.agent.id, done.agents[0].to);
        assert!(env.hosts.check("MacMini", Some(mine)).await.is_ok());
    }
);

/// `old` re-logged in: the token minted by the re-login replaces it (one machine).
async fn relogin(store: &dyn Store, old: TokenId) -> TokenId {
    let new = common::token(store).await;
    store
        .replace_token(old, &format!("test-hash-{new}"))
        .await
        .unwrap();
    new
}

// A re-login after the rename: the new token has no alias rows of its own, yet a bridge it
// starts with the old name still reaches the renamed agents (aliases are per machine).
store_matrix!(host_alias_follows_a_relogin_after_rename, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let old = common::token(&*env.store).await;
    env.session(old, KEY, "Mac", "claude-code").await;
    env.hosts.rename(old, "MacMini").await.unwrap();
    let new = relogin(&*env.store, old).await;
    assert_eq!(
        env.store.host_alias(new, "Mac").await.unwrap().as_deref(),
        Some("MacMini")
    );
    assert_eq!(
        env.store.host_alias(old, "Mac").await.unwrap().as_deref(),
        Some("MacMini")
    );
    assert_eq!(env.store.host_alias(new, "MacMini").await.unwrap(), None);
});

// The rename came from the newer token: the older one (a bridge still running on it) finds
// the alias too.
store_matrix!(
    host_alias_from_an_older_token_after_newer_rename,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let old = common::token(&*env.store).await;
        env.session(old, KEY, "Mac", "claude-code").await;
        let new = relogin(&*env.store, old).await;
        env.hosts.rename(new, "MacMini").await.unwrap();
        assert_eq!(
            env.store.host_alias(old, "Mac").await.unwrap().as_deref(),
            Some("MacMini")
        );
        assert_eq!(
            env.store.host_alias(new, "Mac").await.unwrap().as_deref(),
            Some("MacMini")
        );
    }
);

// Another machine's token never sees this machine's alias, re-login or not.
store_matrix!(host_alias_ignores_another_machines_alias, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let mine = common::token(&*env.store).await;
    env.session(mine, KEY, "Mac", "claude-code").await;
    env.hosts.rename(mine, "MacMini").await.unwrap();
    let other = common::token(&*env.store).await;
    assert_eq!(env.store.host_alias(other, "Mac").await.unwrap(), None);
    let other_relogin = relogin(&*env.store, other).await;
    assert_eq!(
        env.store.host_alias(other_relogin, "Mac").await.unwrap(),
        None
    );
    let mine_relogin = relogin(&*env.store, mine).await;
    assert_eq!(
        env.store
            .host_alias(mine_relogin, "Mac")
            .await
            .unwrap()
            .as_deref(),
        Some("MacMini")
    );
});

// Chained renames across a re-login lead to the newest name; when the family's rows ever
// disagree (two older tokens renamed the same name apart), the newest row wins.
store_matrix!(host_alias_prefers_the_newest_family_row, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let first = common::token(&*env.store).await;
    env.session(first, KEY, "Mac", "claude-code").await;
    env.hosts.rename(first, "MBP").await.unwrap();
    env.clock.advance(Duration::seconds(5));
    let second = relogin(&*env.store, first).await;
    env.hosts.rename(second, "MacMini").await.unwrap();
    for old in ["Mac", "MBP"] {
        assert_eq!(
            env.store.host_alias(second, old).await.unwrap().as_deref(),
            Some("MacMini"),
            "{old}"
        );
    }

    // Two tokens both replaced by one re-login, each with its own alias of `Air`.
    let a = common::token(&*env.store).await;
    env.session(a, "github.com/acme/api", "Air", "codex").await;
    env.hosts.rename(a, "AirOld").await.unwrap();
    env.clock.advance(Duration::seconds(5));
    let b = common::token(&*env.store).await;
    // Another project: the first `Air` agent is folded into `AirOld` by now.
    env.session(b, "github.com/acme/cli", "Air", "codex").await;
    env.hosts.rename(b, "AirNew").await.unwrap();
    let joined = relogin(&*env.store, a).await;
    env.store
        .replace_token(b, &format!("test-hash-{joined}"))
        .await
        .unwrap();
    assert_eq!(
        env.store.host_alias(a, "Air").await.unwrap().as_deref(),
        Some("AirOld"),
        "a token's own row comes first"
    );
    assert_eq!(
        env.store
            .host_alias(joined, "Air")
            .await
            .unwrap()
            .as_deref(),
        Some("AirNew")
    );
});
