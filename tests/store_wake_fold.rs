//! Wake-up state across a project merge (adopting a git remote): wake settings, wake
//! attempts, work requests and routing resolve a folded agent or project to its survivor.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, Address, Adoption, Eligibility, Importance, Message, MessageId, MessageKind, PlanState,
    ProjectId, ProjectWakeSettings, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus,
    TurnState, WakeAttempt, WakeChannel, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::wake::{RouteOutcome, WakeService};
use axle::store::{AttemptQuery, RequestAdmission, RequestInsert, Store, TaskInsert};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const FOLDER: &str = "0123456789abcdef";
const LOCAL: &str = "local/mac/axl-saas";
const GIT: &str = "github.com/acme/axle-saas";

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    token: axle::domain::TokenId,
}

/// The agents of a merged pair: `folded` (the local project's claude-code agent on `mac`),
/// folded into `survivor` (the git project's agent of the same host and harness).
struct Merged {
    folded: Resolved,
    survivor: Resolved,
    local: ProjectId,
    target: ProjectId,
}

impl Env {
    async fn new(store: Arc<dyn Store>) -> Self {
        let token = common::token(&*store).await;
        Self {
            store,
            clock: Arc::new(TestClock::new(T0)),
            token,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self, key: &str, folder: Option<&str>, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: folder.map(str::to_string),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: self.token,
            },
        )
        .await
        .unwrap()
    }

    /// A local project with an agent, a git project with its twin, then the folder gains
    /// the remote and is adopted.
    async fn local_agent(&self) -> (Resolved, ProjectId) {
        let a = self.session(LOCAL, Some(FOLDER), "mac").await;
        let local = a.project.clone().unwrap().id;
        (a, local)
    }

    async fn merge(&self, folded: Resolved, local: ProjectId) -> Merged {
        let survivor = self.session(GIT, None, "mac").await;
        let target = survivor.project.clone().unwrap().id;
        self.session(GIT, Some(FOLDER), "mac").await;
        let out = IdentityService::adopt(&*self.store, &*self.clock, local)
            .await
            .unwrap();
        assert!(matches!(out, Adoption::Merged(_)), "{out:?}");
        assert_eq!(
            self.store
                .get_agent(folded.agent.id)
                .await
                .unwrap()
                .unwrap()
                .id,
            survivor.agent.id
        );
        Merged {
            folded,
            survivor,
            local,
            target,
        }
    }

    async fn merged(&self) -> Merged {
        let (a, local) = self.local_agent().await;
        self.merge(a, local).await
    }

    fn attempt(&self, from: &Resolved) -> WakeAttempt {
        WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger: WakeTrigger::PeerPost,
            task_id: None,
            session_id: None,
            from_agent_id: Some(from.agent.id),
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at: self.now(),
        }
    }

    fn sent_by(&self, from: &Resolved) -> AttemptQuery {
        AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Sent,
            session: None,
            task: None,
            from_agent: Some(from.agent.id),
            triggers: None,
            since: T0 - Duration::hours(1),
            per_prompt: false,
        }
    }

    /// A task as the services build it, with its first event and message.
    fn task(
        &self,
        project: ProjectId,
        by: Actor,
        status: TaskStatus,
        chain: Vec<ProjectId>,
        key: Option<&str>,
    ) -> (Task, TaskEvent, Message) {
        let now = self.now();
        let task = Task {
            id: TaskId::new(),
            project_id: project,
            parent_id: None,
            title: "roll the users".into(),
            body: String::new(),
            status,
            owner_session_id: None,
            owner_agent_id: None,
            lease_expires_at: None,
            lease_epoch: 0,
            lease_ttl: None,
            eligibility: Eligibility::default(),
            created_by: by,
            created_at: now,
            updated_at: now,
            done_at: None,
            acked_at: None,
            version: 0,
            expected_prs: None,
            requires_plan: false,
            plan_state: PlanState::None,
            sanctioned: status == TaskStatus::Open,
            request_depth: chain.len() as u32,
            origin_task_id: None,
            request_chain: chain,
            request_dedupe_key: key.map(str::to_string),
            rank: None,
            plan_only: false,
            docs: Vec::new(),
            priority: axle::domain::Priority::Normal,
            size: axle::store::TaskSize::default(),
            requirements: axle::store::TaskRequirements::default(),
            delivery_stage: None,
            block: None,
        };
        let event = TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task.id,
            at: now,
            actor: by,
            kind: TaskEventKind::Created,
            note: None,
            payload: None,
        };
        let first = Message {
            id: MessageId::new(),
            project_id: Some(project),
            from: by,
            to: Address::Task(task.id),
            subject: Some(task.title.clone()),
            body: String::new(),
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::Message,
            options: Vec::new(),
        };
        (task, event, first)
    }

    fn admission(&self) -> RequestAdmission {
        RequestAdmission {
            dedupe_since: self.now() - Duration::minutes(10),
            rate_since: self.now() - Duration::hours(1),
            per_hour: 10,
            pending_cap: 10,
        }
    }

    async fn request(&self, by: &Resolved, project: ProjectId, key: &str) -> RequestInsert {
        let actor = Actor::Agent(by.agent.id, by.session.id);
        let (task, event, first) = self.task(
            project,
            actor,
            TaskStatus::Requested,
            vec![project],
            Some(key),
        );
        self.store
            .insert_request(&task, None, &event, &first, &self.admission())
            .await
            .unwrap()
    }

    /// Makes `s` wakeable and idle since `ago` before now, heartbeating now.
    async fn idle(&self, s: &Resolved, ago: Duration) {
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                self.now() - ago,
            )
            .await
            .unwrap();
        self.store
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
    }
}

store_matrix!(wake_settings_follow_a_merged_project, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let m = env.merged().await;
    let mut settings = ProjectWakeSettings::defaults(m.local);
    settings.headless_enabled = true;
    env.store
        .put_wake_settings(&settings, env.now())
        .await
        .unwrap();
    // Written against the old id, the settings belong to the surviving project.
    assert!(
        env.store
            .wake_settings(m.target)
            .await
            .unwrap()
            .headless_enabled
    );
    assert!(
        env.store
            .wake_settings(m.local)
            .await
            .unwrap()
            .headless_enabled
    );
});

store_matrix!(wake_attempts_count_for_the_surviving_agent, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let (a, local) = env.local_agent().await;
    // One attempt before the merge, one after it still carrying the folded id.
    env.store
        .insert_wake_attempt(&env.attempt(&a))
        .await
        .unwrap();
    let m = env.merge(a, local).await;
    env.store
        .insert_wake_attempt(&env.attempt(&m.folded))
        .await
        .unwrap();
    let by_survivor = env.sent_by(&m.survivor);
    assert_eq!(
        env.store.count_wake_attempts(&by_survivor).await.unwrap(),
        2
    );
    let by_folded = env.sent_by(&m.folded);
    assert_eq!(env.store.count_wake_attempts(&by_folded).await.unwrap(), 2);
});

store_matrix!(
    requests_resolve_folded_sender_project_and_chain,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let (a, local) = env.local_agent().await;
        // Filed before the merge by the agent that is then folded.
        assert_eq!(
            env.request(&a, local, "before").await,
            RequestInsert::Inserted
        );
        let m = env.merge(a, local).await;
        let since = env.now() - Duration::hours(1);
        for who in [m.folded.agent.id, m.survivor.agent.id] {
            assert_eq!(env.store.count_requests_by(who, since).await.unwrap(), 1);
        }
        for p in [m.local, m.target] {
            assert_eq!(env.store.count_pending_requests(p).await.unwrap(), 1);
        }
        // The survivor's identical request dedupes against the folded agent's.
        assert!(matches!(
            env.request(&m.survivor, m.target, "before").await,
            RequestInsert::Existing(_)
        ));
        assert!(
            env.store
                .find_request(m.survivor.agent.id, m.target, "before", since)
                .await
                .unwrap()
                .is_some()
        );

        // A request still carrying the folded ids is stored against the survivors.
        let actor = Actor::Agent(m.folded.agent.id, m.folded.session.id);
        let (task, event, first) = env.task(
            m.local,
            actor,
            TaskStatus::Requested,
            vec![m.local],
            Some("after"),
        );
        assert_eq!(
            env.store
                .insert_request(&task, None, &event, &first, &env.admission())
                .await
                .unwrap(),
            RequestInsert::Inserted
        );
        let stored = env.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(stored.project_id, m.target);
        assert_eq!(stored.request_chain, vec![m.target]);
        assert!(matches!(
            stored.created_by,
            Actor::Agent(agent, _) if agent == m.survivor.agent.id
        ));
        for who in [m.folded.agent.id, m.survivor.agent.id] {
            assert_eq!(env.store.count_requests_by(who, since).await.unwrap(), 2);
        }
    }
);

store_matrix!(insert_task_resolves_a_folded_request_chain, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let m = env.merged().await;
    let (task, event, first) =
        env.task(m.local, Actor::Human, TaskStatus::Open, vec![m.local], None);
    assert_eq!(
        env.store
            .insert_task(&task, &[], None, None, &event, &first, &[])
            .await
            .unwrap(),
        TaskInsert::Inserted { sanctioned: true }
    );
    let stored = env.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(stored.project_id, m.target);
    assert_eq!(stored.request_chain, vec![m.target]);
});

store_matrix!(routing_excludes_a_folded_requester, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let m = env.merged().await;
    let wake = WakeService::new(env.store.clone(), env.clock.clone(), &config());
    // The survivor's session is free and first in line (idle longest); another agent's
    // session is free too.
    env.idle(&m.survivor, Duration::minutes(2)).await;
    let other = env.session(GIT, None, "laptop").await;
    env.idle(&other, Duration::seconds(30)).await;
    let (task, event, first) = env.task(m.target, Actor::Human, TaskStatus::Open, Vec::new(), None);
    env.store
        .insert_task(&task, &[], None, None, &event, &first, &[])
        .await
        .unwrap();
    // The requester is the folded id: its survivor's sessions are still its own.
    let out = wake
        .route(&task, WakeTrigger::AutoStart, Some(m.folded.agent.id))
        .await
        .unwrap();
    assert_eq!(
        out,
        RouteOutcome::Routed {
            session: other.session.id,
            agent: other.agent.id,
        }
    );
});
