//! Stacked PR discovery and lifecycle feedback through the GitHub poller.

use crate::common;
use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
use axle::delivery::github::poller::{Poller, PollerHandle};
use axle::domain::{
    DeliveryStage, PrState, Project, SessionId, Task, TaskEventKind, WakeKind, WakeOutcome,
    WakeTrigger,
};
use axle::events::EventBus;
use axle::http::AppState;
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask};
use axle::service::wake::WakeService;
use axle::settings::SettingScope;
use axle::store::{AttemptQuery, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-02 10:00 UTC);
const REPO: &str = "github.com/acme/web";
const LIST: &str = "/repos/acme/web/pulls?state=all&sort=updated&direction=desc&per_page=50";

fn pull(number: i64, head: &str, sha: &str, base: &str) -> Value {
    json!({
        "number": number,
        "state": "open",
        "title": format!("Change {number}"),
        "html_url": format!("https://github.com/acme/web/pull/{number}"),
        "merged_at": null,
        "merge_commit_sha": null,
        "head": { "ref": head, "sha": sha },
        "base": { "ref": base, "repo": { "default_branch": "main" } },
        "mergeable": true,
        "mergeable_state": "clean",
        "user": { "login": "mario" }
    })
}

fn merged_pull(number: i64, head: &str, sha: &str) -> Value {
    let mut merged = pull(number, head, sha, "main");
    merged["state"] = json!("closed");
    merged["merged_at"] = json!("2026-12-02T09:55:00Z");
    merged["merge_commit_sha"] = json!("deaf123");
    merged
}

fn conflicting(mut pull: Value) -> Value {
    pull["mergeable_state"] = json!("dirty");
    pull
}

struct Fx {
    stub: GithubStub,
    store: Arc<dyn Store>,
    _db: common::TempDb,
    clock: Arc<TestClock>,
    state: AppState,
    poller: Poller,
    owner: axle::service::identity::Resolved,
    project: Project,
}

async fn fx() -> Fx {
    fx_with_merge(true).await
}

async fn fx_with_merge(merge_token: bool) -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let config = ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("token".into()),
        "AXL_GITHUB_API_URL" => Some(stub.url.clone()),
        _ => None,
    })
    .unwrap();
    let mut state = AppState::new(store.clone(), clock.clone(), config);
    state.poller = Some(PollerHandle::new());
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(PurposeTokens {
            read: Some(SecretToken::new("read-token".into())),
            merge: merge_token.then(|| SecretToken::new("write-token".into())),
        }),
        store.clone(),
        clock.clone(),
    );
    let poller = Poller::new(&state, client, Arc::new(|_| {}));
    let (token, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &TestClock::new(T0),
        IdentityInput {
            project_key: Some(REPO.into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    state
        .delivery
        .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    Fx {
        stub,
        store,
        _db: db,
        clock,
        state,
        poller,
        owner,
        project,
    }
}

async fn three_task_stack() -> (Fx, Task, Task, Task, String, String, String) {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let other = f.claimed("Other PR", 103).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let other_ref = format!("feat/{}-other", axle::domain::short_id(other.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &other_ref, "dd4444", "main"),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.stub.get(
        "/repos/acme/web/pulls/101",
        vec![
            StubResponse::ok(initial[0].clone())
                .etag("\"parent-v1\"")
                .conditional()
                .header("x-ratelimit-remaining", "30"),
        ],
    );
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "dd4444")]);
    f.poller.cycle().await;
    (f, parent, child, other, parent_ref, child_ref, other_ref)
}

impl Fx {
    fn restart_poller(&mut self) {
        let client = GithubClient::new(
            self.stub.url.clone(),
            Arc::new(PurposeTokens {
                read: Some(SecretToken::new("read-token".into())),
                merge: Some(SecretToken::new("write-token".into())),
            }),
            self.store.clone(),
            self.clock.clone(),
        );
        self.poller = Poller::new(&self.state, client, Arc::new(|_| {}));
    }

    fn fail_poll_store_once(&mut self, method: &'static str) {
        self.fail_poll_store_once_with_merge(method, true);
    }

    fn fail_poll_store_once_with_merge(&mut self, method: &'static str, merge_token: bool) {
        let store = common::pausing_store::PausingStore::new(self.store.clone());
        store.fail_once(method);
        let store_trait: Arc<dyn Store> = store;
        self.state.store = store_trait.clone();
        self.state.delivery = Arc::new(
            DeliveryService::new(store_trait.clone(), self.clock.clone())
                .with_events(self.state.bus.clone())
                .with_wake(self.state.wake.clone()),
        );
        let client = GithubClient::new(
            self.stub.url.clone(),
            Arc::new(PurposeTokens {
                read: Some(SecretToken::new("read-token".into())),
                merge: merge_token.then(|| SecretToken::new("write-token".into())),
            }),
            store_trait,
            self.clock.clone(),
        );
        self.poller = Poller::new(&self.state, client, Arc::new(|_| {}));
    }

    fn pause_poll_store_on(
        &mut self,
        method: &'static str,
    ) -> (
        Arc<common::pausing_store::PausingStore>,
        common::pausing_store::Paused,
    ) {
        let store = common::pausing_store::PausingStore::new(self.store.clone());
        let paused = store.pause_at(method);
        let store_trait: Arc<dyn Store> = store.clone();
        self.state.store = store_trait.clone();
        self.state.delivery = Arc::new(
            DeliveryService::new(store_trait.clone(), self.clock.clone())
                .with_events(self.state.bus.clone())
                .with_wake(self.state.wake.clone()),
        );
        let client = GithubClient::new(
            self.stub.url.clone(),
            Arc::new(PurposeTokens {
                read: Some(SecretToken::new("read-token".into())),
                merge: Some(SecretToken::new("write-token".into())),
            }),
            store_trait,
            self.clock.clone(),
        );
        self.poller = Poller::new(&self.state, client, Arc::new(|_| {}));
        (store, paused)
    }

    fn advance_poll_interval(&self) {
        self.clock.advance(time::Duration::seconds(120));
        self.state
            .poller
            .as_ref()
            .unwrap()
            .nudge(axle::delivery::links::RepoRef::parse("acme/web").unwrap());
    }

    async fn claimed(&self, title: &str, number: i64) -> Task {
        let task = self
            .state
            .tasks
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, task.id).await.unwrap();
        self.state
            .delivery
            .link_pr(
                Caller::Agent(&self.owner),
                task.id,
                &format!("https://github.com/acme/web/pull/{number}"),
            )
            .await
            .unwrap()
    }

    fn list(&self, prs: Vec<Value>) {
        self.stub.get(LIST, vec![StubResponse::ok(json!(prs))]);
    }

    fn reads(&self, prs: Vec<Value>) {
        for pr in prs {
            let number = pr["number"].as_i64().unwrap();
            self.stub.get(
                &format!("/repos/acme/web/pulls/{number}"),
                vec![StubResponse::ok(pr)],
            );
        }
    }

    fn quiet(&self, prs: &[(i64, &str)]) {
        for (number, sha) in prs {
            self.stub.get(
                &format!("/repos/acme/web/commits/{sha}/check-runs?per_page=100"),
                vec![StubResponse::ok(json!({"check_runs": []}))],
            );
            self.stub.get(
                &format!("/repos/acme/web/commits/{sha}/status?per_page=100"),
                vec![StubResponse::ok(
                    json!({"state": "pending", "statuses": []}),
                )],
            );
            self.stub.get(
                &format!("/repos/acme/web/pulls/{number}/reviews?per_page=100"),
                vec![StubResponse::ok(json!([]))],
            );
            self.stub.get(
                &format!("/repos/acme/web/pulls/{number}/comments?sort=created&direction=desc&per_page=100"),
                vec![StubResponse::ok(json!([]))],
            );
            self.stub.get(
                &format!("/repos/acme/web/issues/{number}/comments?per_page=100"),
                vec![StubResponse::ok(json!([]))],
            );
        }
    }

    async fn restack_wakes(&self, task: axle::domain::TaskId) -> usize {
        self.wake_attempts_for(task, WakeTrigger::Restack).await
    }

    async fn wake_attempts_for(&self, task: axle::domain::TaskId, trigger: WakeTrigger) -> usize {
        let mut count = 0;
        for outcome in [
            WakeOutcome::Sent,
            WakeOutcome::Delivered,
            WakeOutcome::Claimed,
            WakeOutcome::Expired,
            WakeOutcome::Failed,
            WakeOutcome::Held,
            WakeOutcome::Refused,
            WakeOutcome::Skipped,
            WakeOutcome::Deferred,
        ] {
            count += self
                .store
                .wake_attempts(
                    &AttemptQuery {
                        kind: WakeKind::Wake,
                        outcome,
                        session: None,
                        task: Some(task),
                        from_agent: None,
                        triggers: Some(vec![trigger]),
                        since: T0,
                        per_prompt: true,
                    },
                    10,
                )
                .await
                .unwrap()
                .len();
        }
        count
    }
}

async fn idle_owner(f: &Fx) {
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
}

#[tokio::test]
async fn cross_task_base_records_parent_and_base_change_clears_it() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);

    f.poller.cycle().await;

    let pr = f.store.task_prs(&[child.id]).await.unwrap().remove(0);
    assert_eq!(pr.stacked_on, Some((parent.id, 101)));

    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", "main"),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", "main"),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    let pr = f.store.task_prs(&[child.id]).await.unwrap().remove(0);
    assert_eq!(pr.stacked_on, None, "paths: {:?}", f.stub.paths());
    assert_eq!(pr.state, PrState::Open);
}

#[tokio::test]
async fn omitted_child_from_list_page_keeps_known_stack_parent() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;
    assert_eq!(
        f.store.task_prs(&[child.id]).await.unwrap()[0].stacked_on,
        Some((parent.id, 101))
    );

    f.advance_poll_interval();
    f.list(
        (200..250)
            .map(|number| pull(number, &format!("unlinked-{number}"), "cc3333", "main"))
            .collect(),
    );
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    assert_eq!(
        f.store.task_prs(&[child.id]).await.unwrap()[0].stacked_on,
        Some((parent.id, 101)),
        "an omitted PR on a partial list page must retain its known parent"
    );
}

#[tokio::test]
async fn parent_force_push_is_not_missed_when_pr_list_omits_parent() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(
        (200..250)
            .map(|number| pull(number, &format!("unlinked-{number}"), "cc3333", "main"))
            .collect(),
    );
    f.reads(vec![
        pull(101, &parent_ref, "dd4444", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "dd4444"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...dd4444",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    idle_owner(&f).await;
    f.poller.cycle().await;

    assert!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .any(|message| message
                .subject
                .as_deref()
                .is_some_and(|s| s.contains("force-pushed")))
    );
    assert_eq!(f.restack_wakes(child.id).await, 1);

    let parent_pr = f.store.task_pr(parent.id).await.unwrap().unwrap();
    assert_eq!(parent_pr.head_sha.as_deref(), Some("dd4444"));

    f.advance_poll_interval();
    f.clock.advance(time::Duration::seconds(1));
    f.list(
        (200..250)
            .map(|number| pull(number, &format!("unlinked-{number}"), "cc3333", "main"))
            .collect(),
    );
    f.reads(vec![
        pull(101, &parent_ref, "ee5555", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "ee5555"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/dd4444...ee5555",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 3
        }))],
    );
    idle_owner(&f).await;
    f.poller.cycle().await;
    assert_eq!(
        f.store
            .task_pr(parent.id)
            .await
            .unwrap()
            .unwrap()
            .head_sha
            .as_deref(),
        Some("dd4444"),
        "a capped second wake must leave the parent snapshot retryable"
    );
    assert_eq!(
        f.store
            .task_pr(child.id)
            .await
            .unwrap()
            .unwrap()
            .restack_sha
            .as_deref(),
        Some("dd4444"),
        "a capped second wake must leave the restack cursor on the prior tip"
    );

    f.clock.advance(time::Duration::hours(1));
    f.advance_poll_interval();
    idle_owner(&f).await;
    f.list(
        (200..250)
            .map(|number| pull(number, &format!("unlinked-{number}"), "cc3333", "main"))
            .collect(),
    );
    f.reads(vec![
        pull(101, &parent_ref, "ee5555", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "ee5555"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/dd4444...ee5555",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 3
        }))],
    );
    f.poller.cycle().await;
    assert_eq!(
        f.store
            .task_pr(parent.id)
            .await
            .unwrap()
            .unwrap()
            .head_sha
            .as_deref(),
        Some("ee5555"),
        "single-PR read must advance after notice; paths: {:?}; wake: {:?}; session: {:?}",
        f.stub.paths(),
        f.store.last_wake_sent(f.owner.session.id).await.unwrap(),
        f.store.get_session(f.owner.session.id).await.unwrap()
    );
    assert_eq!(
        f.store
            .task_events(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .count(),
        2,
        "the next rewrite must compare from the immediately previous tip"
    );
}

#[tokio::test]
async fn restack_wake_outbox_failure_retries_with_same_event_id() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    let wrapper = common::pausing_store::PausingStore::new(f.store.clone());
    wrapper.fail_once("WakeRequested");
    let store: Arc<dyn Store> = wrapper;
    let bus = EventBus::new(store.clone(), f.clock.clone());
    let mut events = bus.subscribe();
    f.state.store = store.clone();
    f.state.bus = bus.clone();
    f.state.wake = Arc::new(
        WakeService::new(store.clone(), f.clock.clone(), &f.state.config).with_events(bus),
    );
    f.state.delivery = Arc::new(
        DeliveryService::new(store.clone(), f.clock.clone())
            .with_events(f.state.bus.clone())
            .with_wake(f.state.wake.clone()),
    );
    let client = GithubClient::new(
        f.stub.url.clone(),
        Arc::new(PurposeTokens {
            read: Some(SecretToken::new("read-token".into())),
            merge: Some(SecretToken::new("write-token".into())),
        }),
        store,
        f.clock.clone(),
    );
    f.poller = Poller::new(&f.state, client, Arc::new(|_| {}));

    let changed = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.advance_poll_interval();
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
    f.list(changed.clone());
    f.reads(changed.clone());
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    f.poller.cycle().await;
    assert_eq!(f.restack_wakes(child.id).await, 1);
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(
                event,
                axle::events::Event::WakeRequested {
                    trigger: WakeTrigger::Restack,
                    ..
                }
            ),
            "failed outbox insert must not broadcast a restack wake"
        );
    }

    f.restart_poller();
    f.advance_poll_interval();
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
    f.list(changed.clone());
    f.reads(changed.clone());
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.poller.cycle().await;
    let expected_id = format!("restack-{}-cc3333", child.id);
    let mut wake_id = None;
    while let Ok(event) = events.try_recv() {
        if let axle::events::Event::WakeRequested {
            trigger: WakeTrigger::Restack,
            id,
            ..
        } = event
        {
            wake_id = id;
        }
    }
    assert_eq!(wake_id.as_deref(), Some(expected_id.as_str()));
    assert_eq!(
        f.restack_wakes(child.id).await,
        1,
        "retry must not log another sent wake"
    );

    f.restart_poller();
    f.list(changed.clone());
    f.reads(changed);
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.poller.cycle().await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(
                event,
                axle::events::Event::WakeRequested {
                    trigger: WakeTrigger::Restack,
                    ..
                }
            ),
            "a completed wake must not be published twice"
        );
    }
    assert_eq!(f.restack_wakes(child.id).await, 1);

    f.advance_poll_interval();
    f.clock.advance(time::Duration::seconds(1));
    f.clock.advance(time::Duration::hours(1));
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
    let next = vec![
        pull(101, &parent_ref, "dd4444", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(next.clone());
    f.reads(next.clone());
    f.quiet(&[(101, "dd4444"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/cc3333...dd4444",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 3
        }))],
    );
    f.poller.cycle().await;
    let next_id = format!("restack-{}-dd4444", child.id);
    let mut next_wake_id = None;
    while let Ok(event) = events.try_recv() {
        if let axle::events::Event::WakeRequested {
            trigger: WakeTrigger::Restack,
            id,
            ..
        } = event
        {
            next_wake_id = id;
        }
    }
    assert_eq!(
        next_wake_id.as_deref(),
        Some(next_id.as_str()),
        "paths: {:?}; parent: {:?}; child: {:?}",
        f.stub.paths(),
        f.store.task_pr(parent.id).await.unwrap(),
        f.store.task_pr(child.id).await.unwrap()
    );
    assert_eq!(f.restack_wakes(child.id).await, 2);
}

#[tokio::test]
async fn busy_steerable_restack_outbox_retry_reuses_the_sent_attempt() {
    let mut f = fx().await;
    let task = f.claimed("Steerable restack", 102).await;
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Busy),
            Some(axle::domain::WakeChannel::CodexAppServer),
            now,
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();

    let wrapper = common::pausing_store::PausingStore::new(f.store.clone());
    wrapper.fail_once("WakeRequested");
    let store: Arc<dyn Store> = wrapper;
    let bus = EventBus::new(store.clone(), f.clock.clone());
    let mut events = bus.subscribe();
    f.state.store = store.clone();
    f.state.bus = bus.clone();
    f.state.wake = Arc::new(
        WakeService::new(store.clone(), f.clock.clone(), &f.state.config).with_events(bus),
    );
    f.state.delivery = Arc::new(
        DeliveryService::new(store.clone(), f.clock.clone())
            .with_events(f.state.bus.clone())
            .with_wake(f.state.wake.clone()),
    );

    let expected_id = format!("restack-{}-cc3333", task.id);
    assert!(
        f.state
            .wake
            .wake_restack_owner(&task, &expected_id)
            .await
            .is_err()
    );
    assert_eq!(
        f.store
            .last_wake_sent(f.owner.session.id)
            .await
            .unwrap()
            .unwrap()
            .detail
            .as_deref(),
        Some(expected_id.as_str()),
        "the steer attempt must retain its stable restack id"
    );
    assert_eq!(f.restack_wakes(task.id).await, 1);
    assert!(
        f.state
            .wake
            .wake_restack_owner(&task, &expected_id)
            .await
            .unwrap()
    );
    let event = events.try_recv().expect("retry must publish the wake");
    let axle::events::Event::WakeRequested { id, .. } = event else {
        panic!("expected a restack wake")
    };
    assert_eq!(id.as_deref(), Some(expected_id.as_str()));
    assert!(
        events.try_recv().is_err(),
        "only one stable-ID prompt is published"
    );
    assert_eq!(
        f.restack_wakes(task.id).await,
        1,
        "retry must not add a Sent attempt"
    );
}

#[tokio::test]
async fn busy_owner_retries_restack_wake_without_advancing_cursor() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Busy),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now,
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
    let changed = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(changed.clone());
    f.reads(changed.clone());
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    f.poller.cycle().await;
    assert_eq!(
        f.store
            .task_pr(child.id)
            .await
            .unwrap()
            .unwrap()
            .restack_sha,
        None,
        "busy owner deferral must leave the restack cursor retryable"
    );
    assert_eq!(f.restack_wakes(child.id).await, 0);

    f.advance_poll_interval();
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
    f.list(changed.clone());
    f.reads(changed.clone());
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    idle_owner(&f).await;
    f.poller.cycle().await;
    assert_eq!(
        f.store
            .task_pr(child.id)
            .await
            .unwrap()
            .unwrap()
            .restack_sha
            .as_deref(),
        Some("cc3333")
    );
    assert_eq!(f.restack_wakes(child.id).await, 1);
}

#[tokio::test]
async fn agent_only_restack_wake_defers_retry_until_an_idle_session() {
    let f = fx().await;
    let mut events = f.state.bus.subscribe();
    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Busy),
            Some(axle::domain::WakeChannel::CodexAppServer),
            now,
        )
        .await
        .unwrap();
    assert!(
        events.try_recv().is_err(),
        "busy owner must not get a generic wake"
    );
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
    let id = "restack-task-cc3333";
    assert!(
        !f.state
            .wake
            .wake_restack_agent(f.owner.agent.id, id)
            .await
            .unwrap()
    );
    assert!(
        f.store
            .pending_wakes(Some(f.owner.session.id))
            .await
            .unwrap()
            .is_empty()
    );

    let now = f.clock.now();
    f.store
        .report_turn(
            f.owner.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(f.owner.session.id, now)
        .await
        .unwrap();
    assert!(
        f.state
            .wake
            .wake_restack_agent(f.owner.agent.id, id)
            .await
            .unwrap()
    );
    let event = events.try_recv().unwrap();
    let axle::events::Event::WakeRequested { id: wake_id, .. } = event else {
        panic!("expected an agent restack wake")
    };
    assert_eq!(wake_id.as_deref(), Some(id));
}

#[tokio::test]
async fn same_task_ancestor_force_push_is_followed() {
    let f = fx().await;
    let task = f.claimed("Same-task stack", 101).await;
    f.state
        .delivery
        .link_pr(
            Caller::Agent(&f.owner),
            task.id,
            "https://github.com/acme/web/pull/102",
        )
        .await
        .unwrap();
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(task.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(task.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    f.poller.cycle().await;
    assert_eq!(
        f.restack_wakes(task.id).await,
        1,
        "paths: {:?}",
        f.stub.paths()
    );
    assert!(
        f.store
            .task_thread(task.id)
            .await
            .unwrap()
            .iter()
            .any(|message| message
                .subject
                .as_deref()
                .is_some_and(|s| s.contains("force-pushed")))
    );
}

#[tokio::test]
async fn stacked_child_conflict_gets_restack_instructions() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        conflicting(pull(102, &child_ref, "bb2222", &parent_ref)),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(conflicting(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        )))],
    );

    f.poller.cycle().await;
    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    let notes = f.store.task_thread(child.id).await.unwrap();
    let note = notes.iter().find(|m| {
        m.subject
            .as_deref()
            .is_some_and(|s| s.contains("conflicts"))
    });
    let note =
        note.unwrap_or_else(|| panic!("a stacked conflict note; paths: {:?}", f.stub.paths()));
    assert!(note.body.contains("gh stack rebase"), "{}", note.body);
    assert!(note.body.contains("git rebase --onto"), "{}", note.body);
    assert!(
        note.body.contains("parent PR is still open"),
        "{}",
        note.body
    );
}

#[tokio::test]
async fn parent_force_push_sends_one_restack_note_to_the_top_task() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    idle_owner(&f).await;
    f.poller.cycle().await;

    let events = f.store.task_events(child.id).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .count(),
        1,
        "paths: {:?}",
        f.stub.paths()
    );
    assert_eq!(
        f.restack_wakes(child.id).await,
        1,
        "PR cursor: {:?}; messages: {:?}",
        f.store.task_prs(&[child.id]).await.unwrap(),
        f.store.task_thread(child.id).await.unwrap()
    );
    let notes = f.store.task_thread(child.id).await.unwrap();
    let note = notes
        .iter()
        .find(|message| {
            message
                .subject
                .as_deref()
                .is_some_and(|s| s.contains("Restack"))
        })
        .expect("one restack note on the top child's task");
    assert!(note.body.contains("aa1111"), "{}", note.body);
    assert!(note.body.contains("cc3333"), "{}", note.body);

    f.restart_poller();
    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.poller.cycle().await;
    let events = f.store.task_events(child.id).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .count(),
        1
    );
    assert_eq!(f.restack_wakes(child.id).await, 1);
}

#[tokio::test]
async fn parent_force_push_notifies_each_sibling_leaf_owner() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let first = f.claimed("First child", 102).await;
    let (token, _) = f.state.auth.create("sibling-owner").await.unwrap();
    let sibling_owner = IdentityService::resolve(
        &*f.store,
        &TestClock::new(T0),
        IdentityInput {
            project_key: Some(REPO.into()),
            host: "sibling-host".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    let second = f
        .state
        .tasks
        .create(
            Caller::Agent(&sibling_owner),
            NewTask {
                project_id: f.project.id,
                title: "Second child".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    f.state
        .tasks
        .claim(&sibling_owner, second.id)
        .await
        .unwrap();
    let second = f
        .state
        .delivery
        .link_pr(
            Caller::Agent(&sibling_owner),
            second.id,
            "https://github.com/acme/web/pull/103",
        )
        .await
        .unwrap();
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let first_ref = format!("feat/{}-first", axle::domain::short_id(first.id));
    let second_ref = format!("feat/{}-second", axle::domain::short_id(second.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &first_ref, "bb2222", &parent_ref),
        pull(103, &second_ref, "dd4444", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial);
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "dd4444")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    let rewritten = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &first_ref, "bb2222", &parent_ref),
        pull(103, &second_ref, "dd4444", &parent_ref),
    ];
    f.list(rewritten.clone());
    f.reads(rewritten);
    f.quiet(&[(101, "cc3333"), (102, "bb2222"), (103, "dd4444")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    idle_owner(&f).await;
    let now = f.clock.now();
    f.store
        .report_turn(
            sibling_owner.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    f.store
        .touch_heartbeat(sibling_owner.session.id, now)
        .await
        .unwrap();
    f.poller.cycle().await;

    for (task, leaf_number) in [(&first, 102), (&second, 103)] {
        assert_eq!(f.restack_wakes(task.id).await, 1, "task {}", task.id);
        let note = f
            .store
            .task_thread(task.id)
            .await
            .unwrap()
            .into_iter()
            .find(|message| {
                message
                    .subject
                    .as_deref()
                    .is_some_and(|subject| subject.contains("Restack"))
            })
            .expect("each sibling owner gets a restack note");
        assert!(
            note.body.contains(&format!("#101 → #{leaf_number}")),
            "task {} must receive restack guidance",
            task.id
        );
    }
}

#[tokio::test]
async fn parent_force_push_targets_deepest_child_in_three_task_stack() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let middle = f.claimed("Middle", 102).await;
    let top = f.claimed("Top", 103).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let middle_ref = format!("feat/{}-middle", axle::domain::short_id(middle.id));
    let top_ref = format!("feat/{}-top", axle::domain::short_id(top.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &middle_ref, "bb2222", &parent_ref),
        pull(103, &top_ref, "dd4444", &middle_ref),
    ];
    f.list(initial.clone());
    f.reads(initial);
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "dd4444")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    let rewritten = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &middle_ref, "bb2222", &parent_ref),
        pull(103, &top_ref, "dd4444", &middle_ref),
    ];
    f.list(rewritten.clone());
    f.reads(rewritten);
    f.quiet(&[(101, "cc3333"), (102, "bb2222"), (103, "dd4444")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    idle_owner(&f).await;
    f.poller.cycle().await;

    assert_eq!(f.restack_wakes(parent.id).await, 0);
    assert_eq!(f.restack_wakes(middle.id).await, 0);
    assert_eq!(f.restack_wakes(top.id).await, 1);
    let event = f
        .store
        .task_events(top.id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.kind == TaskEventKind::Restack)
        .expect("the deepest child's task records the restack");
    assert_eq!(event.payload.unwrap()["chain"], json!([101, 102, 103]));
    let note = f
        .store
        .task_thread(top.id)
        .await
        .unwrap()
        .into_iter()
        .find(|message| {
            message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("Restack"))
        })
        .expect("one guidance note on the top task");
    assert!(note.body.contains("#101 → #102 → #103"), "{}", note.body);
}

#[tokio::test]
async fn competing_restack_claim_does_not_duplicate_successful_wake() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    idle_owner(&f).await;

    let (_wrapper, mut paused) = f.pause_poll_store_on("claim_restack");
    let cycle = f.poller.cycle();
    tokio::pin!(cycle);
    tokio::select! {
        _ = &mut cycle => panic!("poller should pause at the restack claim"),
        _ = paused.reached() => {
            assert!(f
                .store
                .claim_restack("https://github.com/acme/web/pull/102", "cc3333")
                .await
                .unwrap());
            paused.resume();
            cycle.await;
        }
    }

    assert_eq!(f.restack_wakes(child.id).await, 1);
    assert!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .any(|message| message
                .subject
                .as_deref()
                .is_some_and(|s| s.contains("force-pushed")))
    );
}

#[tokio::test]
async fn failed_restack_note_is_retried_without_duplicate_markers() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.fail_poll_store_once("insert_message");
    for _ in 0..2 {
        f.advance_poll_interval();
        f.list(vec![
            pull(101, &parent_ref, "cc3333", "main"),
            pull(102, &child_ref, "bb2222", &parent_ref),
        ]);
        f.reads(vec![
            pull(101, &parent_ref, "cc3333", "main"),
            pull(102, &child_ref, "bb2222", &parent_ref),
        ]);
        f.quiet(&[(101, "cc3333"), (102, "bb2222")]);
        f.stub.get(
            "/repos/acme/web/compare/aa1111...cc3333",
            vec![StubResponse::ok(json!({
                "status": "diverged",
                "ahead_by": 1,
                "behind_by": 2
            }))],
        );
        f.poller.cycle().await;
        if f.restack_wakes(child.id).await == 1 {
            break;
        }
        f.restart_poller();
    }

    let events = f.store.task_events(child.id).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == TaskEventKind::Restack)
            .count(),
        1
    );
    assert_eq!(
        f.restack_wakes(child.id).await,
        1,
        "PR cursor: {:?}; messages: {:?}; paths: {:?}",
        f.store.task_prs(&[child.id]).await.unwrap(),
        f.store.task_thread(child.id).await.unwrap(),
        f.stub.paths()
    );
    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|s| s.contains("force-pushed")))
            .count(),
        1
    );
}

#[tokio::test]
async fn rewritten_ancestor_marker_suppresses_only_until_child_conflict_clears() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let top = f.claimed("Top", 103).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let top_ref = format!("feat/{}-top", axle::domain::short_id(top.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &top_ref, "dd4444", &child_ref),
    ];
    f.list(initial.clone());
    f.reads(initial);
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "dd4444")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    let rewritten = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &top_ref, "dd4444", &child_ref),
    ];
    f.list(rewritten.clone());
    f.reads(rewritten);
    f.quiet(&[(101, "cc3333"), (102, "bb2222"), (103, "dd4444")]);
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "diverged",
            "ahead_by": 1,
            "behind_by": 2
        }))],
    );
    f.poller.cycle().await;
    assert!(
        f.store
            .task_events(top.id)
            .await
            .unwrap()
            .iter()
            .any(|event| event.kind == TaskEventKind::Restack)
    );

    f.advance_poll_interval();
    let conflicted = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
        conflicting(pull(103, &top_ref, "dd4444", &child_ref)),
    ];
    f.list(conflicted.clone());
    f.reads(conflicted);
    f.quiet(&[(101, "cc3333"), (102, "bb2222"), (103, "dd4444")]);
    f.poller.cycle().await;

    assert_eq!(
        f.wake_attempts_for(top.id, WakeTrigger::PrConflict).await,
        0
    );
    assert!(
        !f.store
            .task_thread(top.id)
            .await
            .unwrap()
            .iter()
            .any(|message| message
                .subject
                .as_deref()
                .is_some_and(|s| s.contains("conflicts")))
    );

    f.advance_poll_interval();
    let clean_after_restack = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &top_ref, "ee5555", &child_ref),
    ];
    f.list(clean_after_restack.clone());
    f.reads(clean_after_restack);
    f.quiet(&[(101, "cc3333"), (102, "bb2222"), (103, "ee5555")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    let conflicting_again = vec![
        pull(101, &parent_ref, "cc3333", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
        conflicting(pull(103, &top_ref, "ff6666", &child_ref)),
    ];
    f.list(conflicting_again.clone());
    f.reads(conflicting_again);
    f.quiet(&[(101, "cc3333"), (102, "bb2222"), (103, "ff6666")]);
    f.poller.cycle().await;

    assert_eq!(
        f.wake_attempts_for(top.id, WakeTrigger::PrConflict).await,
        1,
        "a new child head that conflicts after a confirmed clean state must wake even when its parent tip is unchanged"
    );
    assert_eq!(
        f.store
            .task_thread(top.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|s| s.contains("conflicts")))
            .count(),
        1
    );
}

#[tokio::test]
async fn failed_child_get_keeps_merged_parent_list_retryable() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.stub.get(
        LIST,
        vec![
            StubResponse::ok(json!(initial.clone()))
                .etag("\"stack-v1\"")
                .conditional(),
        ],
    );
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;
    let list_key = format!("GET {LIST}");
    assert_eq!(
        f.store.get_etag(&list_key).await.unwrap().as_deref(),
        Some("\"stack-v1\"")
    );

    f.advance_poll_interval();
    let merged = vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.stub.get(
        LIST,
        vec![
            StubResponse::ok(json!(merged.clone()))
                .etag("\"stack-v2\"")
                .conditional(),
        ],
    );
    f.reads(merged);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![
            StubResponse::json(422, json!({"message": "temporary failure"})),
            StubResponse::ok(pull(102, &child_ref, "bb2222", &parent_ref)),
            StubResponse::ok(pull(102, &child_ref, "bb2222", "main")),
        ],
    );
    f.stub.get(
        "/repos/acme/web/commits/deaf123",
        vec![StubResponse::ok(
            json!({"parents": [{"sha": "aa"}, {"sha": "bb"}]}),
        )],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.poller.cycle().await;
    let remaining = f.store.delivery_in_flight().await.unwrap();
    assert!(
        remaining.iter().any(|row| row.task.id == parent.id),
        "the failed retarget must leave the parent row available for retry"
    );
    assert_eq!(
        f.store.get_etag(&list_key).await.unwrap().as_deref(),
        Some("\"stack-v1\""),
        "a failed child read must not commit the changed list ETag"
    );

    f.advance_poll_interval();
    f.stub.clear();
    f.poller.cycle().await;
    let list_request = f
        .stub
        .requests()
        .into_iter()
        .find(|request| request.path_and_query == LIST)
        .expect("the failed list pass must be fetched again");
    assert_eq!(
        list_request.if_none_match, None,
        "an incomplete list pass is fetched unconditionally on retry"
    );
    assert_eq!(
        f.store.get_etag(&list_key).await.unwrap().as_deref(),
        Some("\"stack-v2\"")
    );
    assert_eq!(
        f.stub
            .requests()
            .iter()
            .filter(|request| request.method == "PATCH"
                && request.path_and_query == "/repos/acme/web/pulls/102")
            .count(),
        1,
        "the retried child read must retarget the PR"
    );
    let child_snapshot = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(child_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(child_snapshot.stacked_on, None);
    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retarget")))
            .count(),
        1,
        "a successful retry records one retarget notice"
    );
}

#[tokio::test]
async fn failed_retarget_notice_keeps_patched_child_linked_for_retry() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;
    f.fail_poll_store_once("insert_message");

    f.advance_poll_interval();
    let mut merged = merged_pull(101, &parent_ref, "aa1111");
    merged["merge_commit_sha"] = Value::Null;
    let pulls = vec![merged, pull(102, &child_ref, "bb2222", &parent_ref)];
    f.list(pulls.clone());
    f.reads(pulls.clone());
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.poller.cycle().await;

    let pending = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(pending.base_ref.as_deref(), Some(parent_ref.as_str()));
    assert_eq!(pending.stacked_on, Some((parent.id, 101)));
    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retargeted after parent")))
            .count(),
        0,
        "a failed notice must not be treated as delivered"
    );

    f.advance_poll_interval();
    f.stub.clear();
    let retry = vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", "main"),
    ];
    f.list(retry.clone());
    f.reads(retry);
    f.poller.cycle().await;

    assert_eq!(
        f.stub
            .requests()
            .iter()
            .filter(|request| request.method == "PATCH"
                && request.path_and_query == "/repos/acme/web/pulls/102")
            .count(),
        0,
        "the already successful GitHub patch must not be repeated"
    );
    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retargeted after parent")))
            .count(),
        1,
        "the retry must persist exactly one notice before clearing the stack link"
    );
    let after = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(after.base_ref.as_deref(), Some("main"));
    assert_eq!(after.stacked_on, None);
}

#[tokio::test]
async fn failed_notice_for_already_retargeted_child_keeps_linked_child_for_retry() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;
    f.fail_poll_store_once("insert_message");

    f.advance_poll_interval();
    let mut merged = merged_pull(101, &parent_ref, "aa1111");
    merged["merge_commit_sha"] = Value::Null;
    let pulls = vec![merged, pull(102, &child_ref, "bb2222", "main")];
    f.list(pulls.clone());
    f.reads(pulls.clone());
    f.poller.cycle().await;

    let pending = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(pending.base_ref.as_deref(), Some(parent_ref.as_str()));
    assert_eq!(pending.stacked_on, Some((parent.id, 101)));

    f.advance_poll_interval();
    f.stub.clear();
    f.list(pulls.clone());
    f.reads(pulls);
    f.poller.cycle().await;

    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retargeted after parent")))
            .count(),
        1,
        "a retry must persist exactly one notice even when GitHub retargeted before the first read"
    );
    let after = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(after.base_ref.as_deref(), Some("main"));
    assert_eq!(after.stacked_on, None);
}

#[tokio::test]
async fn automatic_retarget_notice_repairs_snapshot_after_write_failure() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;
    f.fail_poll_store_once("update_pr_snapshot");

    f.advance_poll_interval();
    f.stub.clear();
    let mut merged = merged_pull(101, &parent_ref, "aa1111");
    merged["merge_commit_sha"] = Value::Null;
    let pulls = vec![merged, pull(102, &child_ref, "bb2222", &parent_ref)];
    f.list(pulls.clone());
    f.reads(pulls.clone());
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.poller.cycle().await;

    let note_count = || async {
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| {
                message
                    .subject
                    .as_deref()
                    .is_some_and(|subject| subject.contains("retargeted after parent PR #101"))
            })
            .count()
    };
    assert_eq!(note_count().await, 1);
    assert_eq!(
        f.store
            .task_pr(child.id)
            .await
            .unwrap()
            .unwrap()
            .base_ref
            .as_deref(),
        Some(parent_ref.as_str()),
        "the injected snapshot failure must leave the persisted base stale"
    );

    f.advance_poll_interval();
    f.stub.clear();
    f.list(pulls.clone());
    // The merged list still carries the stale child base; the durable automatic notice must
    // supply the target needed to repair the local snapshot.
    f.reads(vec![pull(101, &parent_ref, "aa1111", "main")]);
    f.poller.cycle().await;

    let requests = f.stub.requests();
    assert!(!requests.iter().any(|request| {
        request.method == "PATCH" && request.path_and_query == "/repos/acme/web/pulls/102"
    }));
    assert_eq!(note_count().await, 1, "retry must not duplicate the notice");
    let repaired = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(repaired.base_ref.as_deref(), Some("main"));
    assert_eq!(repaired.stacked_on, None);
}

#[tokio::test]
async fn automatic_retarget_retry_keeps_surviving_open_ancestor_link() {
    let mut f = fx().await;
    let ancestor = f.claimed("Ancestor", 101).await;
    let parent = f.claimed("Parent", 102).await;
    let child = f.claimed("Child", 103).await;
    let ancestor_ref = format!("feat/{}-ancestor", axle::domain::short_id(ancestor.id));
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &ancestor_ref, "aa1111", "main"),
        pull(102, &parent_ref, "bb2222", &ancestor_ref),
        pull(103, &child_ref, "cc3333", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "cc3333")]);
    f.poller.cycle().await;
    f.fail_poll_store_once("update_pr_snapshot");

    f.advance_poll_interval();
    f.stub.clear();
    let mut merged = merged_pull(102, &parent_ref, "bb2222");
    merged["base"] = json!({"ref": ancestor_ref});
    merged["merge_commit_sha"] = Value::Null;
    let pulls = vec![
        pull(101, &ancestor_ref, "aa1111", "main"),
        merged,
        pull(103, &child_ref, "cc3333", &parent_ref),
    ];
    f.list(pulls.clone());
    f.reads(pulls.clone());
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/103",
        vec![StubResponse::ok(json!({"base": ancestor_ref}))],
    );
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.stub.clear();
    f.list(pulls.clone());
    f.reads(vec![
        pull(101, &ancestor_ref, "aa1111", "main"),
        merged_pull(102, &parent_ref, "bb2222"),
    ]);
    f.poller.cycle().await;

    let repaired = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(repaired.base_ref.as_deref(), Some(ancestor_ref.as_str()));
    assert_eq!(repaired.stacked_on, Some((ancestor.id, 101)));
}

#[tokio::test]
async fn merged_parent_retargets_open_child_with_write_token() {
    let f = fx().await;
    assert!(
        axle::service::settings::effective(&*f.store, Some(f.project.id))
            .await
            .unwrap()
            .retarget_stacked()
    );
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        ))],
    );
    f.stub.get(
        "/repos/acme/web/commits/deaf123",
        vec![StubResponse::ok(
            json!({"parents": [{"sha": "aa"}, {"sha": "bb"}]}),
        )],
    );
    f.poller.cycle().await;

    let patches: Vec<_> = f
        .stub
        .requests()
        .into_iter()
        .filter(|request| request.method == "PATCH")
        .collect();
    assert_eq!(patches.len(), 1, "{patches:?}; paths: {:?}", f.stub.paths());
    assert_eq!(patches[0].path_and_query, "/repos/acme/web/pulls/102");
    assert_eq!(
        serde_json::from_str::<Value>(&patches[0].body).unwrap()["base"],
        "main"
    );
    assert_eq!(
        patches[0].authorization.as_deref(),
        Some("Bearer write-token")
    );
    assert!(
        f.store.task_prs(&[child.id]).await.unwrap()[0]
            .stacked_on
            .is_none()
    );
    let notes = f.store.task_thread(child.id).await.unwrap();
    assert!(
        notes
            .iter()
            .any(|message| message.body.contains("no rebase is needed")),
        "{notes:?}"
    );
}

#[tokio::test]
async fn squash_merge_guidance_uses_the_latest_merged_parent_head_as_cutoff() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "dd4444", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial);
    f.quiet(&[(101, "aa1111"), (102, "dd4444")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    let mut merged_parent = merged_pull(101, &parent_ref, "cc3333");
    merged_parent["merge_commit_sha"] = Value::Null;
    let merged = vec![
        merged_parent.clone(),
        pull(102, &child_ref, "dd4444", &parent_ref),
    ];
    f.list(merged.clone());
    f.reads(merged);
    f.quiet(&[(101, "cc3333"), (102, "dd4444")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "dd4444",
            &parent_ref,
        ))],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.poller.cycle().await;

    // The parent advanced from aa1111 to cc3333 after the last poll, and the child head
    // already contains those parent commits. Replaying them from aa1111 would duplicate work.
    let note = f
        .store
        .task_thread(child.id)
        .await
        .unwrap()
        .into_iter()
        .find(|message| {
            message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retargeted"))
        })
        .expect("merged parent retarget guidance");
    assert!(
        note.body.contains("git rebase --onto origin/main cc3333"),
        "{}",
        note.body
    );
    assert!(
        !note.body.contains("git rebase --onto origin/main aa1111"),
        "{}",
        note.body
    );
}

#[tokio::test]
async fn merged_parent_pull_without_list_retargets_child() {
    let (f, _parent, child, _other, parent_ref, child_ref, other_ref) = three_task_stack().await;
    f.advance_poll_interval();
    let mut merged_parent = merged_pull(101, &parent_ref, "aa1111");
    merged_parent["merge_commit_sha"] = Value::Null;
    let pulls = vec![
        merged_parent.clone(),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &other_ref, "dd4444", "main"),
    ];
    f.list(pulls.clone());
    f.reads(pulls);
    f.stub.get(
        "/repos/acme/web/pulls/101",
        vec![
            StubResponse::ok(merged_parent)
                .etag("\"parent-v2\"")
                .conditional(),
        ],
    );
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        ))],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.stub.clear();
    let report = f.poller.cycle().await;
    let requests = f.stub.requests();
    assert_eq!(report.requests, 3, "requests: {requests:?}");
    assert!(
        !requests
            .iter()
            .any(|request| request.path_and_query == LIST)
    );
    assert!(requests.iter().any(|request| {
        request.method == "GET" && request.path_and_query == "/repos/acme/web/pulls/101"
    }));
    assert!(requests.iter().any(|request| {
        request.method == "GET" && request.path_and_query == "/repos/acme/web/pulls/102"
    }));
    assert!(requests.iter().any(|request| {
        request.method == "PATCH" && request.path_and_query == "/repos/acme/web/pulls/102"
    }));
    let child_snapshot = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(child_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(child_snapshot.stacked_on, None);
    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retarget")))
            .count(),
        1
    );
}

#[tokio::test]
async fn rewritten_parent_merged_on_pull_only_path_applies_merge_and_retargets_child() {
    let (f, parent, child, _other, parent_ref, child_ref, other_ref) = three_task_stack().await;
    f.advance_poll_interval();
    let mut merged_parent = merged_pull(101, &parent_ref, "cc3333");
    merged_parent["merge_commit_sha"] = Value::Null;
    let pulls = vec![
        merged_parent.clone(),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &other_ref, "dd4444", "main"),
    ];
    f.reads(pulls);
    f.stub.get(
        "/repos/acme/web/pulls/101",
        vec![
            StubResponse::ok(merged_parent)
                .etag("\"parent-v2\"")
                .conditional(),
        ],
    );
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        ))],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.stub.clear();

    let report = f.poller.cycle().await;
    let requests = f.stub.requests();
    assert_eq!(report.requests, 3, "requests: {requests:?}");
    assert!(
        !requests
            .iter()
            .any(|request| request.path_and_query == LIST),
        "the regression must exercise the individual Pull-only path: {requests:?}"
    );
    assert!(requests.iter().any(|request| {
        request.method == "PATCH" && request.path_and_query == "/repos/acme/web/pulls/102"
    }));
    let parent_after = f.state.tasks.get(parent.id).await.unwrap().task;
    assert_eq!(parent_after.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(
        f.store
            .task_pr(child.id)
            .await
            .unwrap()
            .unwrap()
            .base_ref
            .as_deref(),
        Some("main")
    );
}

#[tokio::test]
async fn merged_parent_list_preserves_child_base_before_github_retarget_read() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.stub.get(
        LIST,
        vec![StubResponse::ok(json!(initial.clone())).header("x-ratelimit-remaining", "40")],
    );
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.stub.clear();
    let mut merged_parent = merged_pull(101, &parent_ref, "aa1111");
    merged_parent["merge_commit_sha"] = Value::Null;
    // GitHub can retarget the child before this list snapshot is read. The linked row still
    // carries the old base relationship needed to discover that the merged parent owns it.
    let pulls = vec![
        merged_parent.clone(),
        pull(102, &child_ref, "bb2222", "main"),
    ];
    f.list(pulls.clone());
    f.reads(pulls);
    f.stub.get(
        "/repos/acme/web/pulls/101",
        vec![StubResponse::ok(merged_parent)],
    );
    let report = f.poller.cycle().await;
    let requests = f.stub.requests();
    assert_eq!(report.requests, 4, "requests: {requests:?}");
    assert!(
        requests
            .iter()
            .any(|request| request.path_and_query == LIST),
        "requests: {requests:?}"
    );

    let child_snapshot = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(child_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(child_snapshot.stacked_on, None);
    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retarget")))
            .count(),
        1,
        "the child owner must still receive post-merge retarget guidance"
    );
    let retarget_note = f
        .store
        .task_thread(child.id)
        .await
        .unwrap()
        .into_iter()
        .find(|message| {
            message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retarget"))
        })
        .expect("retarget guidance");
    assert!(retarget_note.body.contains("Restack onto `origin/main`"));
    assert!(
        !retarget_note.body.contains("squash- or rebase-merged"),
        "an unverified merge method must get neutral guidance: {}",
        retarget_note.body
    );
}

#[tokio::test]
async fn merged_parent_with_two_request_cap_reads_child_before_optional_merge_guidance() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    let mut config = (*f.state.config).clone();
    config.github.max_requests = 2;
    f.state.config = Arc::new(config);
    f.restart_poller();

    f.advance_poll_interval();
    f.stub.clear();
    let mut merged = merged_pull(101, &parent_ref, "aa1111");
    merged["merge_commit_sha"] = json!("merge-sha");
    let pulls = vec![merged, pull(102, &child_ref, "bb2222", &parent_ref)];
    f.list(pulls.clone());
    f.reads(pulls);
    f.stub.get(
        "/repos/acme/web/commits/merge-sha",
        vec![StubResponse::ok(json!({"parents": [{"sha": "mainline"}]}))],
    );

    let report = f.poller.cycle().await;

    let requests = f.stub.requests();
    assert_eq!(report.requests, 2, "requests: {requests:?}");
    assert!(
        requests.iter().any(|request| {
            request.method == "GET" && request.path_and_query == "/repos/acme/web/pulls/102"
        }),
        "the required child read must make progress in the first capped cycle: {requests:?}"
    );
    assert_eq!(
        f.store
            .task_thread(child.id)
            .await
            .unwrap()
            .iter()
            .filter(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retargeted after parent")))
            .count(),
        1,
        "the first-cycle child read should deliver retarget guidance"
    );
}

#[tokio::test]
async fn capped_merged_parent_child_reads_rotate_across_siblings() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let first = f.claimed("First child", 102).await;
    let second = f.claimed("Second child", 103).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let first_ref = format!("feat/{}-first", axle::domain::short_id(first.id));
    let second_ref = format!("feat/{}-second", axle::domain::short_id(second.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &first_ref, "bb2222", &parent_ref),
        pull(103, &second_ref, "cc3333", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "cc3333")]);
    f.poller.cycle().await;

    let mut config = (*f.state.config).clone();
    config.github.max_requests = 2;
    f.state.config = Arc::new(config);
    f.restart_poller();
    f.advance_poll_interval();
    f.stub.clear();

    let mut merged = merged_pull(101, &parent_ref, "aa1111");
    merged["merge_commit_sha"] = json!("merge-sha");
    let pulls = vec![
        merged,
        pull(102, &first_ref, "bb2222", &parent_ref),
        pull(103, &second_ref, "cc3333", &parent_ref),
    ];
    f.list(pulls.clone());
    f.reads(pulls.clone());
    f.stub.get(
        "/repos/acme/web/commits/merge-sha",
        vec![StubResponse::ok(json!({"parents": [{"sha": "mainline"}]}))],
    );
    f.poller.cycle().await;
    let first_cycle_children = f
        .stub
        .requests()
        .into_iter()
        .filter(|request| {
            request.method == "GET"
                && ["/repos/acme/web/pulls/102", "/repos/acme/web/pulls/103"]
                    .contains(&request.path_and_query.as_str())
        })
        .map(|request| request.path_and_query)
        .collect::<Vec<_>>();
    assert_eq!(first_cycle_children.len(), 1, "{first_cycle_children:?}");

    f.advance_poll_interval();
    f.stub.clear();
    f.list(pulls.clone());
    f.reads(pulls);
    f.poller.cycle().await;
    let second_cycle_children = f
        .stub
        .requests()
        .into_iter()
        .filter(|request| {
            request.method == "GET"
                && ["/repos/acme/web/pulls/102", "/repos/acme/web/pulls/103"]
                    .contains(&request.path_and_query.as_str())
        })
        .map(|request| request.path_and_query)
        .collect::<Vec<_>>();
    assert_eq!(second_cycle_children.len(), 1, "{second_cycle_children:?}");
    assert_ne!(first_cycle_children, second_cycle_children);
}

#[tokio::test]
async fn budget_deferred_retarget_notices_checkpoint_children_and_advance_parent() {
    let mut f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let first = f.claimed("First child", 102).await;
    let second = f.claimed("Second child", 103).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let first_ref = format!("feat/{}-first", axle::domain::short_id(first.id));
    let second_ref = format!("feat/{}-second", axle::domain::short_id(second.id));
    let initial = vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &first_ref, "bb2222", &parent_ref),
        pull(103, &second_ref, "cc3333", &parent_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "cc3333")]);
    f.poller.cycle().await;

    let mut config = (*f.state.config).clone();
    config.github.max_requests = 2;
    f.state.config = Arc::new(config);
    f.restart_poller();

    let mut cycle_requests = Vec::new();
    for _ in 0..30 {
        f.advance_poll_interval();
        f.stub.clear();
        let mut merged = merged_pull(101, &parent_ref, "aa1111");
        merged["merge_commit_sha"] = Value::Null;
        let pulls = vec![
            merged,
            pull(102, &first_ref, "bb2222", &parent_ref),
            pull(103, &second_ref, "cc3333", &parent_ref),
        ];
        f.list(pulls.clone());
        f.reads(pulls);
        f.poller.cycle().await;
        cycle_requests.push(f.stub.paths());
        assert!(f.stub.requests().len() <= 2);
        if f.state
            .tasks
            .get(parent.id)
            .await
            .unwrap()
            .task
            .delivery_stage
            == Some(DeliveryStage::Merged)
        {
            break;
        }
    }

    assert_eq!(
        f.state
            .tasks
            .get(parent.id)
            .await
            .unwrap()
            .task
            .delivery_stage,
        Some(DeliveryStage::Merged),
        "durable manual retarget notices must let the merged parent lifecycle finish; cycles: {cycle_requests:?}"
    );
    for (task, number) in [(&first, 102), (&second, 103)] {
        let notes = f.store.task_thread(task.id).await.unwrap();
        assert_eq!(
            notes
                .iter()
                .filter(|message| message
                    .subject
                    .as_deref()
                    .is_some_and(|subject| { subject.contains("retargeted after parent PR #101") }))
                .count(),
            1,
            "PR #{number} must get exactly one durable notice"
        );
        let snapshot = f.store.task_pr(task.id).await.unwrap().unwrap();
        assert_eq!(snapshot.base_ref.as_deref(), Some(parent_ref.as_str()));
        assert_eq!(
            snapshot.stacked_on, None,
            "PR #{number} has a durable manual notice, so its parent link should be cleared"
        );
    }
}

#[tokio::test]
async fn merging_multiple_stack_ancestors_retargets_and_guides_leaf_to_surviving_base() {
    let f = fx().await;
    let ancestor = f.claimed("Ancestor", 101).await;
    let middle = f.claimed("Middle", 102).await;
    let leaf = f.claimed("Leaf", 103).await;
    let ancestor_ref = format!("feat/{}-ancestor", axle::domain::short_id(ancestor.id));
    let middle_ref = format!("feat/{}-middle", axle::domain::short_id(middle.id));
    let leaf_ref = format!("feat/{}-leaf", axle::domain::short_id(leaf.id));
    let initial = vec![
        pull(101, &ancestor_ref, "aa1111", "main"),
        pull(102, &middle_ref, "bb2222", &ancestor_ref),
        pull(103, &leaf_ref, "cc3333", &middle_ref),
    ];
    f.list(initial.clone());
    f.reads(initial.clone());
    f.quiet(&[(101, "aa1111"), (102, "bb2222"), (103, "cc3333")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    let mut merged_ancestor = merged_pull(101, &ancestor_ref, "aa1111");
    merged_ancestor["merge_commit_sha"] = json!("ancestor-merge");
    let mut merged_middle = merged_pull(102, &middle_ref, "bb2222");
    merged_middle["base"]["ref"] = json!(ancestor_ref);
    merged_middle["merge_commit_sha"] = json!("middle-merge");
    let merged = vec![
        merged_ancestor,
        merged_middle,
        // GitHub has already moved the leaf to the now-merged intermediate ancestor.
        pull(103, &leaf_ref, "cc3333", &ancestor_ref),
    ];
    f.list(merged.clone());
    f.reads(merged);
    f.stub.get(
        "/repos/acme/web/commits/ancestor-merge",
        vec![StubResponse::ok(json!({"parents": [{"sha": "base"}]}))],
    );
    f.stub.get(
        "/repos/acme/web/commits/middle-merge",
        vec![StubResponse::ok(json!({
            "parents": [{"sha": "ancestor"}, {"sha": "other"}]
        }))],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/103",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );

    f.poller.cycle().await;

    assert!(
        f.stub.requests().iter().any(|request| {
            request.method == "PATCH"
                && request.path_and_query == "/repos/acme/web/pulls/103"
                && request.body.contains("main")
        }),
        "requests: {:?}",
        f.stub.requests()
    );
    let leaf_snapshot = f.store.task_pr(leaf.id).await.unwrap().unwrap();
    assert_eq!(leaf_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(leaf_snapshot.stacked_on, None);
    let note = f
        .store
        .task_thread(leaf.id)
        .await
        .unwrap()
        .into_iter()
        .find(|message| {
            message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("retargeted after parent PR #102"))
        })
        .expect("the leaf owner must receive guidance after both ancestors merged");
    assert!(note.body.contains("origin/main"), "{}", note.body);
    assert!(
        note.body.contains("git rebase --onto origin/main bb2222"),
        "{}",
        note.body
    );
    assert!(!note.body.contains("aa1111"), "{}", note.body);
    assert!(
        !note.body.contains(&format!("origin/{ancestor_ref}")),
        "{}",
        note.body
    );
}

#[tokio::test]
async fn rewritten_parent_fast_forward_still_applies_dirty_conflict_state() {
    let (f, parent, _child, _other, parent_ref, child_ref, other_ref) = three_task_stack().await;
    f.advance_poll_interval();
    let mut updated_parent = conflicting(pull(101, &parent_ref, "cc3333", "main"));
    updated_parent["mergeable"] = Value::Null;
    let pulls = vec![
        updated_parent.clone(),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &other_ref, "dd4444", "main"),
    ];
    f.reads(pulls);
    f.stub.get(
        "/repos/acme/web/pulls/101",
        vec![
            StubResponse::ok(updated_parent)
                .etag("\"parent-v2\"")
                .conditional(),
        ],
    );
    f.stub.get(
        "/repos/acme/web/compare/aa1111...cc3333",
        vec![StubResponse::ok(json!({
            "status": "ahead",
            "ahead_by": 1,
            "behind_by": 0
        }))],
    );
    idle_owner(&f).await;

    f.poller.cycle().await;

    assert_eq!(
        f.wake_attempts_for(parent.id, WakeTrigger::PrConflict)
            .await,
        1,
        "the normal delivery path must wake the owner when a rewritten parent is dirty"
    );
    assert!(
        f.store
            .task_thread(parent.id)
            .await
            .unwrap()
            .iter()
            .any(|message| message
                .subject
                .as_deref()
                .is_some_and(|subject| subject.contains("conflicts")))
    );

    assert_eq!(
        f.wake_attempts_for(parent.id, WakeTrigger::PrConflict)
            .await,
        1,
        "processing the rewritten PR must not duplicate the conflict wake"
    );
}

#[tokio::test]
async fn merged_parent_pull_child_read_failure_preserves_parent_for_retry() {
    let (f, parent, child, _other, parent_ref, child_ref, other_ref) = three_task_stack().await;
    f.advance_poll_interval();
    let mut merged_parent = merged_pull(101, &parent_ref, "aa1111");
    merged_parent["merge_commit_sha"] = Value::Null;
    let pulls = vec![
        merged_parent.clone(),
        pull(102, &child_ref, "bb2222", &parent_ref),
        pull(103, &other_ref, "dd4444", "main"),
    ];
    f.list(pulls.clone());
    f.reads(pulls);
    f.stub.get(
        "/repos/acme/web/pulls/101",
        vec![
            StubResponse::ok(merged_parent)
                .etag("\"parent-v2\"")
                .conditional()
                .header("x-ratelimit-remaining", "100"),
        ],
    );
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![
            StubResponse::json(422, json!({"message": "temporary failure"})),
            StubResponse::ok(pull(102, &child_ref, "bb2222", &parent_ref)),
            StubResponse::ok(pull(102, &child_ref, "bb2222", "main")),
        ],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(json!({"base": "main"}))],
    );
    f.stub.clear();
    let first = f.poller.cycle().await;
    assert!(
        !f.stub
            .requests()
            .iter()
            .any(|request| request.path_and_query == LIST)
    );
    assert_eq!(first.requests, 2);
    assert!(
        f.stub
            .requests()
            .iter()
            .all(|request| request.method != "PATCH")
    );
    let parent_snapshot = f.store.task_pr(parent.id).await.unwrap().unwrap();
    assert_eq!(parent_snapshot.state, PrState::Open);
    assert_eq!(parent_snapshot.head_sha.as_deref(), Some("aa1111"));
    assert_eq!(
        f.store
            .get_etag("GET /repos/acme/web/pulls/101")
            .await
            .unwrap()
            .as_deref(),
        Some("\"parent-v1\"")
    );

    f.advance_poll_interval();
    f.stub.clear();
    f.poller.cycle().await;
    assert!(f.stub.paths().contains(&LIST.to_string()));
    let parent_snapshot = f.store.task_pr(parent.id).await.unwrap().unwrap();
    assert_eq!(parent_snapshot.state, PrState::Merged);
    let child_snapshot = f.store.task_pr(child.id).await.unwrap().unwrap();
    assert_eq!(child_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(child_snapshot.stacked_on, None);
    assert_eq!(
        f.stub
            .requests()
            .iter()
            .filter(|request| request.method == "PATCH"
                && request.path_and_query == "/repos/acme/web/pulls/102")
            .count(),
        1
    );
}

#[tokio::test]
async fn merged_parent_without_write_token_gets_manual_retarget_command() {
    let mut f = fx_with_merge(false).await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    // A transient snapshot failure leaves the parent open in Axle for one more poll, so the
    // same manual command path runs again while GitHub still reports the child on that base.
    // The thread should keep one notice for this parent-child relationship.
    f.fail_poll_store_once_with_merge("update_pr_snapshot", false);
    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        ))],
    );
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        ))],
    );
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        ))],
    );
    f.stub.get(
        "/repos/acme/web/commits/deaf123",
        vec![StubResponse::ok(json!({"parents": [{"sha": "aa"}]}))],
    );
    f.poller.cycle().await;

    assert!(
        !f.stub
            .requests()
            .iter()
            .any(|request| request.method == "PATCH")
    );
    let notes = f.store.task_thread(child.id).await.unwrap();
    let manual: Vec<_> = notes
        .iter()
        .filter(|message| message.body.contains("gh pr edit 102 --base main"))
        .collect();
    assert_eq!(manual.len(), 1, "{notes:?}");
    assert!(manual[0].body.contains("Restack onto `origin/main`"));
}

#[tokio::test]
async fn retarget_setting_off_gets_manual_command_even_with_write_token() {
    let f = fx().await;
    let parent = f.claimed("Parent", 101).await;
    let child = f.claimed("Child", 102).await;
    axle::service::settings::set(
        &*f.store,
        T0,
        SettingScope::Project(f.project.id),
        "delivery.retarget_stacked",
        &json!(false),
    )
    .await
    .unwrap();
    let parent_ref = format!("feat/{}-parent", axle::domain::short_id(parent.id));
    let child_ref = format!("feat/{}-child", axle::domain::short_id(child.id));
    f.list(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        pull(101, &parent_ref, "aa1111", "main"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.poller.cycle().await;

    f.advance_poll_interval();
    f.list(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.reads(vec![
        merged_pull(101, &parent_ref, "aa1111"),
        pull(102, &child_ref, "bb2222", &parent_ref),
    ]);
    f.quiet(&[(101, "aa1111"), (102, "bb2222")]);
    f.stub.get(
        "/repos/acme/web/pulls/102",
        vec![StubResponse::ok(pull(
            102,
            &child_ref,
            "bb2222",
            &parent_ref,
        ))],
    );
    f.poller.cycle().await;

    assert!(
        !f.stub
            .requests()
            .iter()
            .any(|request| request.method == "PATCH")
    );
    let notes = f.store.task_thread(child.id).await.unwrap();
    assert!(
        notes
            .iter()
            .any(|message| message.body.contains("gh pr edit 102 --base main")),
        "{notes:?}"
    );
}
