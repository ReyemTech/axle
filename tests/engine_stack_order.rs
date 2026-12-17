//! `stack_order` end to end: the live rule pass (rules, executor, `ServicePerformer` with the
//! task service) over stored snapshots, with GitHub writes going to the stub.
//!
//! The usual set: parent PR #5 (`feat/5` → `main`) and its siblings #6 (`feat/6`) and #7
//! (`feat/7`), both targeting `feat/5`, each linked to its own task.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::perform::ServicePerformer;
use axle::delivery::engine::registry::ActionHandlers;
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{
    ByPurpose, GithubCredentials, GithubProviders, SecretToken, StaticToken,
};
use axle::domain::{
    Actor, Address, DeliveryStage, Importance, Message, MessageId, MessageKind, SessionId, Task,
    TaskId, TaskStatus, TurnState, WakeChannel, WakeTrigger,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::settings::SettingScope;
use axle::store::{
    ActionOutcome, AttentionThresholds, EngineAction, EngineActionFilter, PrKey, SnapshotWrite,
    Store,
};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    delivery: Arc<DeliveryService>,
    tasks: Arc<TaskService>,
    /// The agent on host `mac`.
    owner: Resolved,
    project: axle::domain::Project,
    stub: GithubStub,
}

async fn session(store: &Arc<dyn Store>, clock: &Arc<TestClock>, host: &str) -> Resolved {
    IdentityService::resolve(
        &**store,
        &**clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: host.into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap()
}

async fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = Arc::new(TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    ));
    let delivery = Arc::new(DeliveryService::new(store.clone(), clock.clone()));
    let owner = session(&store, &clock, "mac").await;
    let project = owner.project.clone().unwrap();
    delivery
        .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    Fx {
        store,
        clock,
        delivery,
        tasks,
        owner,
        project,
        stub: GithubStub::start().await,
    }
}

fn snap(n: i64, target: &str, extra: serde_json::Value) -> PrSnapshot {
    let mut v = json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": n, "state": "open", "draft": false, "title": format!("t{n}"),
            "author": {"login": "octo", "bot": false},
            "source_branch": format!("feat/{n}"), "target_branch": target,
            "default_branch": "main", "head_sha": format!("head{n}"), "base_sha": "base",
            "mergeable": true, "merge_state": "clean",
            "commits": [{"sha": format!("head{n}"), "authors": ["octo"]}],
            "commits_complete": true,
            "files": [
                {"path": "src/shared.rs", "additions": 1, "deletions": 0, "change": "modified"},
                {"path": format!("src/only{n}.rs"), "additions": 1, "deletions": 0,
                 "change": "added"}
            ],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "items": [], "complete": true},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN",
        "stack": {"read_at": "2026-12-09T09:00:00Z", "membership": null}
    });
    merge(&mut v, extra);
    serde_json::from_value(v).unwrap()
}

fn merge(a: &mut serde_json::Value, b: serde_json::Value) {
    match (a, b) {
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k).or_insert(serde_json::Value::Null), v);
            }
        }
        (a, b) => *a = b,
    }
}

fn key(n: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: n,
    }
}

impl Fx {
    /// A task linked to PR `n`, held by `holder` (or open).
    async fn task_pr(&self, n: i64, holder: Option<&Resolved>) -> TaskId {
        let t = self
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        if let Some(h) = holder {
            self.tasks.claim(h, t.id).await.unwrap();
        }
        self.delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        t.id
    }

    async fn unowned_task_pr_created_by_agent(&self, n: i64, creator: &Resolved) -> TaskId {
        let t = self
            .tasks
            .create(
                Caller::Agent(creator),
                NewTask {
                    project_id: self.project.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.delivery
            .link_pr(
                Caller::Agent(creator),
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        t.id
    }

    /// Stores `s` as the engine's snapshot and writes its PR row (as an observation does).
    async fn observed(&self, s: &PrSnapshot) {
        let key = s.key();
        let json = s.to_json();
        self.store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: &s.change.head_sha,
                base_sha: &s.change.base_sha,
                state: s.change.state.as_str(),
                draft: s.change.draft,
                ci: s.checks.rollup.as_str(),
                merge_state: s.change.merge_state.as_str(),
                patch_hash: s.change.patch_hash.as_deref(),
                snapshot: &json,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: s.taken_at,
            })
            .await
            .unwrap();
        self.delivery
            .apply_change(&axle::delivery::engine::project::row_snapshot(s))
            .await
            .unwrap();
    }

    /// The live rule pass; `write`: with a write credential and a writer on the stub.
    fn pass(&self, write: bool) -> RulePass {
        let creds: Option<Arc<dyn GithubCredentials>> = write.then(|| {
            let token: Arc<dyn GithubCredentials> =
                Arc::new(StaticToken(Some(SecretToken::new("ghp_w".into()))));
            Arc::new(ByPurpose(GithubProviders {
                read: token.clone(),
                merge: Some(token),
            })) as Arc<dyn GithubCredentials>
        });
        let writer = creds.clone().map(|w| {
            Arc::new(GithubClient::new(
                self.stub.url.clone(),
                w,
                self.store.clone(),
                self.clock.clone(),
            ))
        });
        let performer = Arc::new(
            ServicePerformer::new(
                self.delivery.clone(),
                writer.clone(),
                Arc::new(ActionHandlers::new()),
            )
            .with_tasks(self.tasks.clone()),
        );
        let log: LogSink = Arc::new(|_| {});
        let pass = RulePass::new(
            self.store.clone(),
            self.clock.clone(),
            "github.com".into(),
            creds,
            Arc::new(Codex),
            log,
        )
        .with_live(performer);
        match writer {
            Some(w) => pass.with_ancestry(w),
            None => pass,
        }
    }

    /// Runs a pass a minute later.
    async fn run(&self, write: bool) {
        self.clock.advance(Duration::minutes(1));
        self.pass(write).run().await;
    }

    /// The set: parent #5 linked to `parent`, siblings #6 and #7 linked to `six` and `seven`.
    async fn set(&self, parent: TaskId, six: TaskId, seven: TaskId) -> (TaskId, TaskId, TaskId) {
        self.observed(&snap(5, "main", json!({}))).await;
        self.observed(&snap(6, "feat/5", json!({}))).await;
        self.observed(&snap(7, "feat/5", json!({}))).await;
        (parent, six, seven)
    }

    /// The ordering tasks `related` to `parent`.
    async fn orders(&self, parent: TaskId) -> Vec<Task> {
        let mut out = Vec::new();
        for l in self.store.task_links(parent).await.unwrap() {
            if l.kind != axle::domain::LinkKind::Relates {
                continue;
            }
            let t = self.store.get_task(l.other(parent)).await.unwrap().unwrap();
            if t.title.starts_with("Order stack:") {
                out.push(t);
            }
        }
        out
    }

    async fn order(&self, parent: TaskId) -> Task {
        let mut o = self.orders(parent).await;
        assert_eq!(o.len(), 1, "{o:?}");
        o.remove(0)
    }

    /// Every ordering task anywhere in the project.
    async fn all_orders(&self) -> Vec<Task> {
        self.store
            .list_tasks(&axle::store::TaskFilter::default())
            .await
            .unwrap()
            .into_iter()
            .filter(|t| t.title.starts_with("Order stack:"))
            .collect()
    }

    /// The engine's questions in `task`'s thread.
    async fn questions(&self, task: TaskId) -> Vec<Message> {
        self.store
            .task_thread(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System && !m.options.is_empty())
            .collect()
    }

    async fn notes(&self, task: TaskId, prefix: &str) -> Vec<String> {
        self.store
            .task_thread(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter(|m| m.subject.as_deref().is_some_and(|s| s.starts_with(prefix)))
            .map(|m| m.body)
            .collect()
    }

    /// `stack_order` rows of `kind` that were performed.
    async fn done(&self, kind: &str) -> Vec<EngineAction> {
        self.store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("stack_order".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.action_kind.as_deref() == Some(kind))
            .filter(|r| r.outcome == ActionOutcome::Done)
            .collect()
    }

    /// Posts `body` in `task`'s thread as `from` (the human, or an agent's `task_post`).
    async fn reply(&self, task: TaskId, from: Actor, body: &str) {
        self.clock.advance(Duration::minutes(1));
        let m = Message {
            id: MessageId::new(),
            project_id: Some(self.project.id),
            from,
            to: Address::Task(task),
            subject: None,
            body: body.into(),
            importance: Importance::Normal,
            task_id: Some(task),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::Message,
            options: Vec::new(),
        };
        self.store.insert_message(&m, None).await.unwrap();
    }

    async fn status(&self, task: TaskId) -> TaskStatus {
        self.store.get_task(task).await.unwrap().unwrap().status
    }

    /// The compare reads sent to the stub.
    fn compares(&self) -> usize {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "GET" && r.path_and_query.contains("/compare/"))
            .count()
    }

    fn patches(&self) -> Vec<(String, String)> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "PATCH")
            .map(|r| (r.path_and_query, r.body))
            .collect()
    }
}

fn options(prs: &[i64]) -> Vec<String> {
    prs.iter().map(|n| format!("#{n} at the bottom")).collect()
}

// 1. The parent PR's task is held by a live agent: it coordinates. One ordering task, a
// top-level task related to the parent PR's task (never its child), routed to that agent,
// with the facts in its body and the question in its thread.
store_matrix!(owner_present_is_asked_in_one_subtask, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let other = session(&f.store, &f.clock, "linux").await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, Some(&other)).await;
    let t7 = f.task_pr(7, None).await;
    f.set(tp, t6, t7).await;
    f.run(true).await;

    let order = f.order(tp).await;
    assert_eq!(order.title, "Order stack: #6 and #7 on feat/5");
    assert_eq!(order.parent_id, None, "related, not a child");
    let parent = f.store.get_task(tp).await.unwrap().unwrap();
    assert_eq!(
        parent.parent_id, None,
        "no parent was put above the parent PR's task"
    );
    assert!(order.body.contains("`src/shared.rs`"), "{}", order.body);
    assert!(
        order
            .body
            .contains("Changed by more than one of them: `src/shared.rs`."),
        "{}",
        order.body
    );
    assert!(order.body.contains("CI passing, 0 open review findings"));
    assert!(
        order.body.contains("Recommendation: #6 at the bottom"),
        "{}",
        order.body
    );
    // Routed to the coordinator alone: only its host and harness may claim it.
    assert_eq!(order.eligibility.host.as_deref(), Some("mac"));
    assert_eq!(order.eligibility.harness.as_deref(), Some("claude-code"));
    let refused = f.tasks.claim(&other, order.id).await.unwrap();
    assert!(
        matches!(refused, axle::service::tasks::ClaimOutcome::NotEligible),
        "{refused:?}"
    );

    let q = f.questions(order.id).await;
    assert_eq!(q.len(), 1, "{q:?}");
    assert_eq!(q[0].to, Address::Agent(f.owner.agent.id));
    assert_eq!(q[0].options, options(&[6, 7]));
    assert_eq!(q[0].from, Actor::Human);
    assert!(q[0].body.contains("Recommended: #6."), "{}", q[0].body);
});

// 2. Nobody holds the parent PR's task and the siblings share no parent task: the human is
// asked, as a Needs you card with the quick replies.
store_matrix!(
    no_owner_asks_the_human,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, None).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        assert_eq!(order.eligibility, axle::domain::Eligibility::default());
        let q = f.questions(order.id).await;
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].to, Address::Human);
        assert_eq!(q[0].options, options(&[6, 7]));
        let (shown, _) = f
            .store
            .human_attention_split(
                50,
                &AttentionThresholds::all(Importance::Normal),
                f.clock.now(),
            )
            .await
            .unwrap();
        let card = shown.iter().find(|m| m.id == q[0].id);
        assert!(card.is_some(), "the question is in Needs you: {shown:?}");
        assert_eq!(card.unwrap().options, options(&[6, 7]));
    }
);

// 3 and 4. The coordinator does not hold the upper PR's task: that task's owner gets the
// rebase commands. The full flow then: decision, push, retarget on the stub, stacked,
// ordering task done. The human answers here; the agent variant is below.
async fn full_flow(store: Arc<dyn Store>, by_agent: bool, retarget_refused: bool) {
    let mut f = fx(store).await;
    let other = session(&f.store, &f.clock, "linux").await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, Some(&f.owner)).await;
    let t7 = if retarget_refused {
        let cfg = axle::config::ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            _ => None,
        })
        .unwrap();
        let wake = Arc::new(axle::service::wake::WakeService::new(
            f.store.clone(),
            f.clock.clone(),
            &cfg,
        ));
        f.delivery =
            Arc::new(DeliveryService::new(f.store.clone(), f.clock.clone()).with_wake(wake));
        f.unowned_task_pr_created_by_agent(7, &other).await
    } else {
        f.task_pr(7, Some(&other)).await
    };
    f.set(tp, t6, t7).await;
    if retarget_refused {
        // #7 sits in stack 3: `gh stack unstack` takes that number, not the PR's.
        f.stub.get(
            "/repos/acme/web/stacks?pull_request=7",
            vec![StubResponse::ok(json!([{
                "id": 3, "number": 3, "open": true,
                "pull_requests": [{"number": 5, "state": "open"}, {"number": 7, "state": "open"}]
            }]))],
        );
    }
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/7",
        vec![if retarget_refused {
            StubResponse::json(422, json!({"message": "Pull request is part of a stack"}))
        } else {
            StubResponse::ok(json!({}))
        }],
    );
    f.run(true).await;
    let order = f.order(tp).await;
    let parent_before = f.status(tp).await;
    // No decision yet: no rebase nudge.
    f.run(true).await;
    let early = f.notes(t7, "Rebase PR #7").await;
    assert!(early.is_empty(), "{early:?}");

    let from = if by_agent {
        Actor::Agent(f.owner.agent.id, f.owner.session.id)
    } else {
        Actor::Human
    };
    f.reply(order.id, from, "#6 at the bottom").await;
    f.run(true).await;
    f.run(true).await;
    let wake = f.notes(t7, "Rebase PR #7 onto PR #6").await;
    assert_eq!(wake.len(), 1, "{wake:?}");
    assert!(
        wake[0]
            .contains("git fetch origin && git rebase --onto origin/feat/6 origin/feat/5 feat/7"),
        "{}",
        wake[0]
    );
    assert!(wake[0].contains("git push --force-with-lease"));
    assert!(
        f.notes(t6, "Rebase PR").await.is_empty(),
        "the lower PR stays"
    );
    assert!(f.patches().is_empty(), "no retarget before the push shows");
    if retarget_refused {
        // The coordinator's session is idle and wakeable, so its wake is recorded.
        let now = f.clock.now();
        f.store
            .report_turn(
                f.owner.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                now - time::Duration::seconds(10),
            )
            .await
            .unwrap();
        f.store
            .touch_heartbeat(f.owner.session.id, now)
            .await
            .unwrap();
    }
    let coordinator_wake_before = f
        .store
        .last_wake_sent(f.owner.session.id)
        .await
        .unwrap()
        .map(|w| w.id);

    // The push: #7's commits now hold #6's head.
    let pushed = json!({"change": {"head_sha": "head7b", "commits": [
        {"sha": "head6", "authors": ["octo"]}, {"sha": "head7b", "authors": ["octo"]}
    ]}});
    f.observed(&snap(7, "feat/5", pushed.clone())).await;
    f.run(true).await;
    let patches = f.patches();
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert_eq!(patches[0].0, "/repos/acme/web/pulls/7");
    assert!(
        patches[0].1.contains("\"base\":\"feat/6\""),
        "{}",
        patches[0].1
    );
    if retarget_refused {
        // GitHub refused retargeting: the coordinator gets relink commands and a wake.
        let relink = f.notes(t7, "Relink stack for PR #7 (order ").await;
        assert_eq!(relink.len(), 1, "{relink:?}");
        assert!(
            relink[0].contains("gh stack unstack 3 && gh stack link 5 6 7"),
            "{relink:?}"
        );
        let addressed = f.inbox_with(f.coordinator(), "gh stack unstack 3").await;
        assert_eq!(addressed.len(), 1, "{addressed:?}");
        assert_eq!(addressed[0].to, Address::Agent(f.owner.agent.id));
        // An agent wake carries no task, so it is read by session.
        let woken = f
            .store
            .last_wake_sent(f.owner.session.id)
            .await
            .unwrap()
            .filter(|w| w.trigger == WakeTrigger::Restack && Some(w.id) != coordinator_wake_before);
        assert!(woken.is_some(), "agent coordinator was not woken");
        // Once the stack is relinked, the refused retarget is tried again and goes through;
        // the guidance is not posted twice.
        f.stub.on(
            "PATCH",
            "/repos/acme/web/pulls/7",
            vec![StubResponse::ok(json!({}))],
        );
        f.clock.advance(Duration::hours(1));
        f.run(true).await;
        assert_eq!(f.patches().len(), 2, "the retarget was not retried");
        assert_eq!(f.notes(t7, "Relink stack for PR #7 (order ").await.len(), 1);
        return;
    }
    assert_eq!(
        f.notes(t7, "Stacked PR #7 retargeted onto PR #6")
            .await
            .len(),
        1
    );
    // GitHub now shows #7 on feat/6: stack_register takes over.
    let mut on6 = pushed.clone();
    merge(&mut on6, json!({"change": {"target_branch": "feat/6"}}));
    f.observed(&snap(7, "feat/6", on6.clone())).await;
    f.run(true).await;
    assert_eq!(f.patches().len(), 1, "retargeted once");
    let register: Vec<_> = f
        .store
        .list_engine_actions(&EngineActionFilter {
            rule: Some("stack_register".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.key.number == 7)
        .map(|r| (r.action_kind, r.reason))
        .collect();
    assert!(
        register
            .iter()
            .any(|r| r.0.as_deref() == Some("create_stack")),
        "{register:?}"
    );
    assert_eq!(
        f.status(order.id).await,
        TaskStatus::Open,
        "not stacked yet"
    );
    // The stack is registered: #7 right above #6.
    let mut stacked = on6;
    merge(
        &mut stacked,
        json!({"stack": {"read_at": "2026-12-09T09:00:00Z", "membership": {
            "number": 40, "position": 3, "size": 3, "open": true, "members": [5, 6, 7]
        }}}),
    );
    f.observed(&snap(7, "feat/6", stacked)).await;
    f.run(true).await;
    assert_eq!(f.status(order.id).await, TaskStatus::Done);
    // The ordering task is no child of the parent PR's task: finishing it leaves that task
    // (and its lease) as it was.
    assert_eq!(f.status(tp).await, parent_before);
    assert!(
        f.store
            .get_task(tp)
            .await
            .unwrap()
            .unwrap()
            .owner_session_id
            .is_some()
    );
    assert_eq!(f.done("close_stack_order").await.len(), 1);
    f.run(true).await;
    assert_eq!(f.done("close_stack_order").await.len(), 1);
    assert_eq!(f.done("wake_stack_order").await.len(), 1);
    assert_eq!(f.done("ask_stack_order").await.len(), 1);
}

store_matrix!(
    full_flow_answered_by_the_human,
    |store: Arc<dyn Store>| async move {
        full_flow(store, false, false).await;
    }
);

store_matrix!(full_flow_answered_by_an_agent_post, |store: Arc<
    dyn Store,
>| async move {
    full_flow(store, true, false).await;
});

store_matrix!(
    registered_stack_retarget_refusal_posts_relink_guidance,
    |store: Arc<dyn Store>| async move {
        full_flow(store, false, true).await;
    }
);

// 3c. #6 is a draft and #7 is ready (the #394 / #396 case): a draft cannot merge first, so
// Axle puts #7 at the bottom without asking. The ordering task holds the decision as its
// answer, #6's owner is asked to rebase onto #7, the push shows, #6 is retargeted, and the
// round is done (stack_register stacks the draft once it is ready).
store_matrix!(
    a_draft_and_one_ready_sibling_are_ordered_without_asking,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let other = session(&f.store, &f.clock, "linux").await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&other)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.observed(&snap(5, "main", json!({}))).await;
        let draft = json!({"change": {"draft": true}});
        f.observed(&snap(6, "feat/5", draft.clone())).await;
        f.observed(&snap(7, "feat/5", json!({}))).await;
        f.stub.on(
            "PATCH",
            "/repos/acme/web/pulls/6",
            vec![StubResponse::ok(json!({}))],
        );
        f.run(true).await;

        let order = f.order(tp).await;
        assert_eq!(order.title, "Order stack: #6 and #7 on feat/5");
        assert!(
            order.body.contains("Decided by Axle: #7 at the bottom"),
            "{}",
            order.body
        );
        assert!(f.questions(order.id).await.is_empty(), "nothing is asked");
        let decided: Vec<Message> = f
            .store
            .task_thread(order.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter(|m| {
                m.body
                    .starts_with("#7 at the bottom (decided by Axle: the others are drafts)")
            })
            .collect();
        assert_eq!(decided.len(), 1, "the decision is posted once");
        assert!(decided[0].options.is_empty());

        // The draft is the upper PR: its owner gets the rebase commands.
        f.run(true).await;
        let wake = f.notes(t6, "Rebase PR #6 onto PR #7").await;
        assert_eq!(wake.len(), 1, "{wake:?}");
        assert!(
            wake[0].contains(
                "git fetch origin && git rebase --onto origin/feat/7 origin/feat/5 feat/6"
            ),
            "{}",
            wake[0]
        );
        assert!(
            f.notes(t7, "Rebase PR").await.is_empty(),
            "the bottom stays"
        );
        assert!(f.patches().is_empty(), "no retarget before the push shows");

        // The push: #6's commits now hold #7's head; it is retargeted onto feat/7.
        let mut pushed = draft.clone();
        merge(
            &mut pushed,
            json!({"change": {"head_sha": "head6b", "commits": [
                {"sha": "head7", "authors": ["octo"]}, {"sha": "head6b", "authors": ["octo"]}
            ]}}),
        );
        f.observed(&snap(6, "feat/5", pushed.clone())).await;
        f.run(true).await;
        let patches = f.patches();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert_eq!(patches[0].0, "/repos/acme/web/pulls/6");
        assert!(
            patches[0].1.contains("\"base\":\"feat/7\""),
            "{}",
            patches[0].1
        );

        // GitHub shows the draft on feat/7: the round is done, though a draft is not
        // stacked yet.
        f.observed(&snap(6, "feat/7", pushed)).await;
        f.run(true).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Done);
        f.run(true).await;
        assert_eq!(f.done("ask_stack_order").await.len(), 1);
        assert_eq!(f.done("wake_stack_order").await.len(), 1);
        assert_eq!(f.done("close_stack_order").await.len(), 1);
        assert!(f.done("escalate_stack_order").await.is_empty());
    }
);

// 3d. A retry of the decided ask that finds the earlier attempt's ordering task (its mark
// write was lost) does not post the decision again: a human's "#N at the bottom" posted
// since stays the answer.
store_matrix!(a_retried_decision_keeps_a_human_answer, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    f.task_pr(6, Some(&f.owner)).await;
    f.task_pr(7, Some(&f.owner)).await;
    f.observed(&snap(5, "main", json!({}))).await;
    f.observed(&snap(6, "feat/5", json!({"change": {"draft": true}})))
        .await;
    f.observed(&snap(7, "feat/5", json!({}))).await;
    f.run(true).await;
    let order = f.order(tp).await;
    f.reply(order.id, Actor::Human, "#6 at the bottom").await;

    // The mark no longer holds the round (as if the first attempt's write was lost).
    let mark = f
        .store
        .engine_marks(&key(5))
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.head_sha == axle::delivery::engine::decide::stack_order::MARK_HEAD)
        .expect("the ordering mark");
    f.store
        .merge_engine_mark(&axle::store::EngineMarkWrite {
            key: &key(5),
            head_sha: &mark.head_sha,
            rule: &mark.rule,
            detail: &json!({"closed": true}),
            now: f.clock.now(),
        })
        .await
        .unwrap();
    f.delivery
        .engine_stack_order_ask(
            &f.tasks,
            &key(6),
            axle::service::delivery::stack_order::OrderAsk {
                parent: 5,
                prs: &[6, 7],
                branch: "feat/5",
                parent_task: tp.as_uuid(),
                coordinator: None,
                recommended: 7,
                choices: &[7],
                decided: Some(7),
                body: "",
            },
        )
        .await
        .unwrap();
    assert_eq!(f.order(tp).await.id, order.id, "the earlier task is reused");
    let thread = f.store.task_thread(order.id).await.unwrap();
    let decided = thread
        .iter()
        .filter(|m| m.body.contains("(decided by Axle: the others are drafts)"))
        .count();
    assert_eq!(decided, 1, "the decision is not posted again");
    assert_eq!(
        thread.last().map(|m| m.body.as_str()),
        Some("#6 at the bottom")
    );
});

// 4b. No write credential: the owner gets the `gh pr edit` command instead of a retarget.
store_matrix!(retarget_without_credential_is_a_note, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, Some(&f.owner)).await;
    let t7 = f.task_pr(7, Some(&f.owner)).await;
    f.set(tp, t6, t7).await;
    f.run(false).await;
    let order = f.order(tp).await;
    f.reply(order.id, Actor::Human, "#6 at the bottom").await;
    f.run(false).await;
    assert_eq!(f.notes(t7, "Rebase PR #7 onto PR #6").await.len(), 1);
    f.observed(&snap(
        7,
        "feat/5",
        json!({"change": {"commits": [{"sha": "head6", "authors": []}]}}),
    ))
    .await;
    f.run(false).await;
    f.run(false).await;
    let note = f.notes(t7, "Retarget PR #7 onto PR #6").await;
    assert_eq!(note.len(), 1, "{note:?}");
    assert!(
        note[0].contains("gh pr edit 7 --base feat/6"),
        "{}",
        note[0]
    );
    assert!(f.patches().is_empty());
});

// 5. Repeated passes, from each sibling's side and from a fresh engine (a restart), create
// one ordering task, one question and, after the decision, one rebase nudge.
store_matrix!(repeated_passes_ask_and_wake_once, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, None).await;
    let t7 = f.task_pr(7, None).await;
    f.set(tp, t6, t7).await;
    for _ in 0..3 {
        f.run(true).await;
    }
    // A restart: a new pass, new performer, same store.
    let restarted = f.pass(true);
    restarted.run().await;
    // Each sibling's side again, after a new observation of each.
    f.observed(&snap(6, "feat/5", json!({}))).await;
    f.run(true).await;
    f.observed(&snap(7, "feat/5", json!({}))).await;
    f.run(true).await;
    assert_eq!(f.all_orders().await.len(), 1);
    let order = f.order(tp).await;
    assert_eq!(f.questions(order.id).await.len(), 1);
    assert_eq!(f.done("ask_stack_order").await.len(), 1);
    f.reply(order.id, Actor::Human, "#7 at the bottom").await;
    for _ in 0..3 {
        f.run(true).await;
    }
    f.pass(true).run().await;
    assert_eq!(f.notes(t6, "Rebase PR #6 onto PR #7").await.len(), 1);
    let stray = f.notes(t7, "Rebase PR").await;
    assert!(stray.is_empty(), "{stray:?}");
    assert_eq!(f.done("wake_stack_order").await.len(), 1);
});

// 6. Three siblings: one question with three quick replies; after "#6 at the bottom", #7 and
// #8 are retargeted onto feat/6, the round closes, and a new round starts on feat/6.
store_matrix!(
    three_siblings_take_two_rounds,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        let t8 = f.task_pr(8, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.observed(&snap(8, "feat/5", json!({}))).await;
        for n in [7, 8] {
            f.stub.on(
                "PATCH",
                &format!("/repos/acme/web/pulls/{n}"),
                vec![StubResponse::ok(json!({}))],
            );
        }
        f.run(true).await;
        let order = f.order(tp).await;
        assert_eq!(order.title, "Order stack: #6, #7 and #8 on feat/5");
        let q = f.questions(order.id).await;
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].options, options(&[6, 7, 8]));
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        f.run(true).await;
        assert_eq!(f.notes(t7, "Rebase PR #7 onto PR #6").await.len(), 1);
        assert_eq!(f.notes(t8, "Rebase PR #8 onto PR #6").await.len(), 1);
        let on = |n: i64, target: &str| {
            snap(
                n,
                target,
                json!({"change": {"commits": [
                    {"sha": "head6", "authors": []}, {"sha": format!("head{n}"), "authors": []}
                ]}}),
            )
        };
        f.observed(&on(7, "feat/5")).await;
        f.observed(&on(8, "feat/5")).await;
        f.run(true).await;
        let mut bases: Vec<_> = f.patches();
        bases.sort();
        assert_eq!(bases.len(), 2, "{bases:?}");
        assert!(bases.iter().all(|(_, b)| b.contains("\"base\":\"feat/6\"")));
        f.observed(&on(7, "feat/6")).await;
        f.observed(&on(8, "feat/6")).await;
        f.run(true).await;
        f.run(true).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Done);
        // The next round: #7 and #8 on feat/6, under #6's task.
        let next = f.order(t6).await;
        assert_eq!(next.title, "Order stack: #7 and #8 on feat/6");
        assert_eq!(f.questions(next.id).await[0].options, options(&[7, 8]));
    }
);

// 7. An agent coordinator does not answer within `needs_you.escalate_after_hours`: the
// question goes to the human once.
store_matrix!(
    stalled_question_escalates_once,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        f.store
            .put_setting(
                SettingScope::User,
                "needs_you.escalate_after_hours",
                Some(&json!(6)),
                "human",
                T0,
            )
            .await
            .unwrap();
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, None).await;
        let t7 = f.task_pr(7, None).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        f.clock.advance(Duration::hours(5));
        f.run(true).await;
        assert_eq!(f.questions(order.id).await.len(), 1, "not yet");
        f.clock.advance(Duration::hours(1));
        f.run(true).await;
        let q = f.questions(order.id).await;
        let rows: Vec<_> = f
            .store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("stack_order".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.key.number, r.reason, r.outcome))
            .collect();
        assert_eq!(q.len(), 2, "{rows:?}");
        assert_eq!(q[1].to, Address::Human);
        assert_eq!(q[1].options, options(&[6, 7]));
        for _ in 0..3 {
            f.run(true).await;
        }
        f.clock.advance(Duration::hours(12));
        f.pass(true).run().await;
        assert_eq!(f.questions(order.id).await.len(), 2);
        assert_eq!(f.done("escalate_stack_order").await.len(), 1);
        let marks = f.store.engine_marks(&key(5)).await.unwrap();
        assert!(marks.iter().any(|m| !m.detail["escalated_at"].is_null()));
    }
);

// 8. `delivery.register_stacks` off: nothing happens.
store_matrix!(
    register_stacks_off_does_nothing,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        f.store
            .put_setting(
                SettingScope::User,
                "delivery.register_stacks",
                Some(&json!(false)),
                "human",
                T0,
            )
            .await
            .unwrap();
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, None).await;
        let t7 = f.task_pr(7, None).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        f.run(true).await;
        assert!(f.all_orders().await.is_empty());
        assert!(f.store.engine_marks(&key(5)).await.unwrap().is_empty());
        let acted: Vec<_> = f
            .store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("stack_order".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.action_kind.is_some())
            .collect();
        assert!(acted.is_empty(), "{acted:?}");
    }
);

// A set the engine closed (here: a sibling closed, so the question was moot) that forms again
// later is a new arrangement: it is asked in a new ordering task, once.
store_matrix!(a_set_that_forms_again_is_asked_again, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, Some(&f.owner)).await;
    let t7 = f.task_pr(7, Some(&f.owner)).await;
    f.set(tp, t6, t7).await;
    f.run(true).await;
    let first = f.order(tp).await;
    // #7 closes: the set broke and the engine cancels the question.
    f.observed(&snap(7, "feat/5", json!({"change": {"state": "closed"}})))
        .await;
    f.run(true).await;
    assert_eq!(f.status(first.id).await, TaskStatus::Cancelled);
    // #7 reopens: the same set again, asked anew.
    f.observed(&snap(7, "feat/5", json!({}))).await;
    f.run(true).await;
    f.run(true).await;
    let orders = f.orders(tp).await;
    assert_eq!(orders.len(), 2, "{orders:?}");
    let second = orders.iter().find(|t| t.id != first.id).unwrap();
    assert_eq!(f.status(second.id).await, TaskStatus::Open);
    assert_eq!(f.done("ask_stack_order").await.len(), 2);
    // Not stalled at once: the new round is timed from its own question.
    assert!(f.done("escalate_stack_order").await.is_empty());
    // The new round closes on its own key: #7 closes again, the second task is cancelled.
    f.observed(&snap(7, "feat/5", json!({"change": {"state": "closed"}})))
        .await;
    f.run(true).await;
    assert_eq!(f.status(second.id).await, TaskStatus::Cancelled);
    assert_eq!(f.done("close_stack_order").await.len(), 2);
});

// Every sibling merged or closed between passes: no sibling's pass reaches the set any more,
// so the parent PR's pass cancels the ordering task. The parent PR's task keeps its status.
store_matrix!(all_siblings_closed_cancels_from_the_parent, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, Some(&f.owner)).await;
    let t7 = f.task_pr(7, Some(&f.owner)).await;
    f.set(tp, t6, t7).await;
    f.run(true).await;
    let order = f.order(tp).await;
    let parent_before = f.status(tp).await;
    f.observed(&snap(6, "feat/5", json!({"change": {"state": "closed"}})))
        .await;
    f.observed(&snap(7, "feat/5", json!({"change": {"state": "closed"}})))
        .await;
    f.run(true).await;
    assert_eq!(f.status(order.id).await, TaskStatus::Cancelled);
    assert_eq!(f.status(tp).await, parent_before);
    f.run(true).await;
    assert_eq!(f.done("close_stack_order").await.len(), 1);
});

// A closed sibling's snapshot older than the pass allows cancels nothing: the PR may have
// reopened. A read is queued; once it is fresh, the round is cancelled.
store_matrix!(
    a_stale_closed_sibling_waits_for_a_fresh_read,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        let at = |n: i64, target: &str, state: &str, clock: &TestClock| {
            snap(
                n,
                target,
                json!({"change": {"state": state}, "taken_at": clock.now().format(&time::format_description::well_known::Rfc3339).unwrap()}),
            )
        };
        f.observed(&at(6, "feat/5", "closed", &f.clock)).await;
        f.clock.advance(Duration::hours(2));
        f.observed(&at(5, "main", "open", &f.clock)).await;
        f.observed(&at(7, "feat/5", "open", &f.clock)).await;
        let six = snap(6, "feat/5", json!({})).key();
        assert!(f.store.engine_work(&six).await.unwrap().is_none());
        let aged = || f.pass(true).with_max_snapshot_age(Duration::minutes(30));
        aged().run().await;
        assert_ne!(f.status(order.id).await, TaskStatus::Cancelled);
        assert!(
            f.store.engine_work(&six).await.unwrap().is_some(),
            "no read queued for the stale closed sibling"
        );
        // The read: #6 is still closed, now freshly.
        f.observed(&at(6, "feat/5", "closed", &f.clock)).await;
        aged().run().await;
        assert_eq!(f.status(order.id).await, TaskStatus::Cancelled);
    }
);

// A third sibling joins while the round for #6 and #7 is still open: no second ordering task
// for the bigger set, so two rounds never pick competing bottoms.
store_matrix!(a_sibling_joining_mid_round_waits, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, Some(&f.owner)).await;
    let t7 = f.task_pr(7, Some(&f.owner)).await;
    f.set(tp, t6, t7).await;
    f.run(true).await;
    let first = f.order(tp).await;
    f.task_pr(8, Some(&f.owner)).await;
    f.observed(&snap(8, "feat/5", json!({}))).await;
    f.run(true).await;
    f.run(true).await;
    let all = f.all_orders().await;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].id, first.id);
    assert_eq!(f.status(first.id).await, TaskStatus::Open);
    assert_eq!(f.done("ask_stack_order").await.len(), 1);
});

// #8 joins feat/5 while the round for #6 and #7 is open; the round goes on, picks #6 and
// moves #7 onto feat/6. #6 and #8 still share feat/5, so no stack can be registered for
// #5 → #6 → #7: the retarget alone completes the first round, and the round for #6 and #8
// is asked next and goes on to its own rebase.
store_matrix!(a_round_finishes_after_a_sibling_joins, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let tp = f.task_pr(5, Some(&f.owner)).await;
    let t6 = f.task_pr(6, Some(&f.owner)).await;
    let t7 = f.task_pr(7, Some(&f.owner)).await;
    f.set(tp, t6, t7).await;
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/7",
        vec![StubResponse::ok(json!({}))],
    );
    f.run(true).await;
    let first = f.order(tp).await;
    let t8 = f.task_pr(8, Some(&f.owner)).await;
    f.observed(&snap(8, "feat/5", json!({}))).await;
    f.run(true).await;
    assert_eq!(f.all_orders().await.len(), 1, "the joiner waits");

    f.reply(first.id, Actor::Human, "#6 at the bottom").await;
    f.run(true).await;
    let pushed = json!({"change": {"head_sha": "head7b", "commits": [
        {"sha": "head6", "authors": ["octo"]}, {"sha": "head7b", "authors": ["octo"]}
    ]}});
    f.observed(&snap(7, "feat/5", pushed.clone())).await;
    f.run(true).await;
    let patches = f.patches();
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert!(
        patches[0].1.contains("\"base\":\"feat/6\""),
        "{}",
        patches[0].1
    );
    // GitHub shows #7 on feat/6, in no stack (stack_register waits for #6 and #8).
    let mut on6 = pushed;
    merge(&mut on6, json!({"change": {"target_branch": "feat/6"}}));
    f.observed(&snap(7, "feat/6", on6)).await;
    f.run(true).await;
    assert_eq!(f.status(first.id).await, TaskStatus::Done);

    // The changed set on feat/5 is asked next, and its round goes on.
    f.run(true).await;
    let all = f.all_orders().await;
    assert_eq!(all.len(), 2, "{all:?}");
    let second = all
        .iter()
        .find(|t| t.id != first.id)
        .expect("a second round");
    assert_eq!(second.title, "Order stack: #6 and #8 on feat/5");
    assert_eq!(second.status, TaskStatus::Open);
    f.reply(second.id, Actor::Human, "#6 at the bottom").await;
    f.run(true).await;
    f.run(true).await;
    let wake = f.notes(t8, "Rebase PR #8 onto PR #6").await;
    assert_eq!(wake.len(), 1, "{wake:?}");
    assert_eq!(f.status(first.id).await, TaskStatus::Done);
    assert_eq!(f.done("close_stack_order").await.len(), 1);
});

// The round was closed by hand: a changed set is not held behind it.
store_matrix!(
    a_hand_closed_round_does_not_hold_a_changed_set,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let first = f.order(tp).await;
        f.tasks.cancel(Caller::Human, first.id).await.unwrap();
        f.task_pr(8, Some(&f.owner)).await;
        f.observed(&snap(8, "feat/5", json!({}))).await;
        f.run(true).await;
        let all = f.all_orders().await;
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(
            all.iter()
                .any(|t| t.title == "Order stack: #6, #7 and #8 on feat/5"
                    && t.status == TaskStatus::Open),
            "{all:?}"
        );
    }
);

// The parent PR merges while the round is open: GitHub retargets #6 and #7 onto `main`, so
// their chain no longer reaches the parent's mark. The parent PR's task was cancelled
// (so the parent PR is no longer passed): only the siblings' pointer marks lead back to the
// round, which is cancelled from their passes.
store_matrix!(
    a_merged_parent_cancels_the_round_from_the_siblings,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, None).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await.id;
        f.tasks.cancel(Caller::Human, tp).await.unwrap();
        f.observed(&snap(5, "main", json!({"change": {"state": "merged"}})))
            .await;
        f.observed(&snap(6, "main", json!({}))).await;
        f.observed(&snap(7, "main", json!({}))).await;
        f.run(true).await;
        assert_eq!(f.status(order).await, TaskStatus::Cancelled);
        assert_eq!(f.status(t6).await, TaskStatus::Claimed);
        assert_eq!(f.status(t7).await, TaskStatus::Claimed);
        f.run(true).await;
        assert_eq!(f.done("close_stack_order").await.len(), 1);
        assert_eq!(f.all_orders().await.len(), 1, "not asked again");
    }
);

// The parent PR and both siblings close: no PR of the round is open, so no pass reaches it
// through the live chain. The closed parent's own pass (its task is still in flight) and the
// closed siblings' passes find it through their marks and cancel it once.
store_matrix!(
    a_closed_parent_and_siblings_cancel_the_round,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        for (n, target) in [(5, "main"), (6, "feat/5"), (7, "feat/5")] {
            f.observed(&snap(n, target, json!({"change": {"state": "closed"}})))
                .await;
        }
        f.run(true).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Cancelled);
        f.run(true).await;
        assert_eq!(f.done("close_stack_order").await.len(), 1);
    }
);

// The order was carried out (#7 targets #6's branch) but not stacked yet when the parent
// merges: GitHub moves #6 onto `main` and leaves #7 on `feat/6`. The round is completed, not
// cancelled.
store_matrix!(
    a_carried_out_order_completes_when_the_parent_merges,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        f.run(true).await;
        let on6 = json!({"change": {"commits": [
            {"sha": "head6", "authors": []}, {"sha": "head7", "authors": []}
        ]}});
        f.observed(&snap(7, "feat/6", on6)).await;
        f.run(true).await;
        assert_eq!(
            f.status(order.id).await,
            TaskStatus::Open,
            "not stacked yet"
        );
        f.observed(&snap(5, "main", json!({"change": {"state": "merged"}})))
            .await;
        f.observed(&snap(6, "main", json!({}))).await;
        f.run(true).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Done);
    }
);

// An upper PR with more commits than GitHub lists: its stored commits never show the lower
// PR's head, so the engine asks GitHub's compare API whether its head contains it, once per
// pair of heads, and retargets it on "ahead".
store_matrix!(
    a_cut_commit_list_is_proven_by_a_compare_read,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.observed(&snap(5, "main", json!({}))).await;
        f.observed(&snap(6, "feat/5", json!({"change": {"head_sha": "aa66"}})))
            .await;
        f.observed(&snap(7, "feat/5", json!({}))).await;
        let _ = (tp, t6);
        f.stub.on(
            "PATCH",
            "/repos/acme/web/pulls/7",
            vec![StubResponse::ok(json!({}))],
        );
        f.stub.on(
            "GET",
            "/repos/acme/web/compare/aa66...bb77",
            vec![StubResponse::ok(common::github_stub::fixtures::compare(
                "ahead",
                &["bb77"],
                31,
            ))],
        );
        f.run(true).await;
        let order = f.all_orders().await.remove(0);
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        f.run(true).await;
        assert_eq!(f.notes(t7, "Rebase PR #7 onto PR #6").await.len(), 1);
        // Pushed: 31 commits, the last 30 listed, #6's head not among them.
        let commits: Vec<_> = (0..30)
            .map(|i| json!({"sha": format!("c{i:02}"), "authors": []}))
            .collect();
        let pushed = json!({"change": {
            "head_sha": "bb77", "commits": commits, "commits_complete": false
        }});
        f.observed(&snap(7, "feat/5", pushed.clone())).await;
        f.run(true).await;
        let patches = f.patches();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert!(
            patches[0].1.contains("\"base\":\"feat/6\""),
            "{}",
            patches[0].1
        );
        assert_eq!(f.compares(), 1);
        f.run(true).await;
        assert_eq!(f.compares(), 1, "cached per pair of heads");
    }
);

// Closing the ordering task fails once: the round stays open (no `closed` flag), so no
// second ordering task starts, and the close is retried until the task is cancelled.
store_matrix!(
    a_failed_close_is_retried_without_a_second_round,
    |store: Arc<dyn Store>| async move {
        use common::pausing_store::PausingStore;
        let ps = PausingStore::new(store);
        let f = fx(ps.clone()).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let first = f.order(tp).await;
        f.observed(&snap(7, "feat/5", json!({"change": {"state": "closed"}})))
            .await;
        ps.fail_once("transition_task");
        f.run(true).await;
        assert_eq!(
            f.status(first.id).await,
            TaskStatus::Open,
            "the close failed"
        );
        // #7 reopens before the retry: still the first round.
        f.observed(&snap(7, "feat/5", json!({}))).await;
        for _ in 0..3 {
            f.run(true).await;
        }
        let all = f.all_orders().await;
        assert_eq!(
            all.len(),
            1,
            "no second round while the first is open: {all:?}"
        );
        assert_eq!(f.done("ask_stack_order").await.len(), 1, "not asked again");
        assert_eq!(f.questions(first.id).await.len(), 1);
        let marks = f.store.engine_marks(&key(5)).await.unwrap();
        assert!(
            marks
                .iter()
                .all(|m| m.detail["closed"].as_bool() != Some(true)),
            "{marks:?}"
        );
        // #7 closes again: this time the close goes through, and only then is it flagged.
        f.observed(&snap(7, "feat/5", json!({"change": {"state": "closed"}})))
            .await;
        for _ in 0..3 {
            f.clock.advance(Duration::minutes(10));
            f.run(true).await;
        }
        assert_eq!(f.status(first.id).await, TaskStatus::Cancelled);
        let marks = f.store.engine_marks(&key(5)).await.unwrap();
        assert!(
            marks
                .iter()
                .any(|m| m.detail["closed"].as_bool() == Some(true)),
            "{marks:?}"
        );
    }
);

// The lower PR moves after the upper's owner was asked to rebase: the owner is asked again,
// for the new head.
store_matrix!(
    a_push_to_the_lower_asks_for_the_rebase_again,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        f.run(true).await;
        assert_eq!(f.notes(t7, "Rebase PR #7 onto PR #6").await.len(), 1);
        // #7 rebased onto head6, then #6 moved on: not proven any more.
        f.observed(&snap(
            7,
            "feat/5",
            json!({"change": {"head_sha": "head7b", "commits": [
                {"sha": "head6", "authors": []}, {"sha": "head7b", "authors": []}
            ]}}),
        ))
        .await;
        f.observed(&snap(
            6,
            "feat/5",
            json!({"change": {"head_sha": "head6b", "commits": [
                {"sha": "head6", "authors": []}, {"sha": "head6b", "authors": []}
            ]}}),
        ))
        .await;
        f.run(true).await;
        f.run(true).await;
        assert_eq!(f.notes(t7, "Rebase PR #7 onto PR #6").await.len(), 2);
        assert!(f.patches().is_empty(), "not retargeted on the old head");
        assert_eq!(f.done("wake_stack_order").await.len(), 2);
    }
);

// #6 was chosen and #7 already moved onto `feat/6`; a newer reply names #7 at the bottom.
// Reversing in place would leave #6 on `feat/7` and #7 on `feat/6`, a loop: the change is
// refused once with how to undo the move, #6 is never asked to rebase onto #7, and the
// earlier order completes.
store_matrix!(
    a_changed_bottom_after_a_retarget_is_refused,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        f.run(true).await;
        let on6 = json!({"change": {"commits": [
            {"sha": "head6", "authors": []}, {"sha": "head7", "authors": []}
        ]}});
        f.observed(&snap(7, "feat/6", on6.clone())).await;
        f.run(true).await;
        f.reply(order.id, Actor::Human, "#7 at the bottom").await;
        for _ in 0..3 {
            f.run(true).await;
        }
        let refused = f.notes(order.id, "PR #6 stays at the bottom").await;
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0].starts_with("The stack order is already being carried out"),
            "{}",
            refused[0]
        );
        assert!(
            refused[0].contains("gh pr edit 7 --base feat/5"),
            "{}",
            refused[0]
        );
        let stray = f.notes(t6, "Rebase PR #6").await;
        assert!(stray.is_empty(), "{stray:?}");
        assert!(f.patches().is_empty(), "nothing retargeted onto feat/7");
        // The earlier order goes on: stacked right above #6, the round is done.
        let mut stacked = on6;
        merge(
            &mut stacked,
            json!({"stack": {"read_at": "2026-12-09T09:00:00Z", "membership": {
                "number": 40, "position": 3, "size": 3, "open": true, "members": [5, 6, 7]
            }}}),
        );
        f.observed(&snap(7, "feat/6", stacked)).await;
        f.run(true).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Done);
        assert_eq!(f.done("note_stack_order_locked").await.len(), 1);
    }
);

// The upper PR's task has no owner and the human created it: a post in its thread reaches
// nobody, so the coordinator (holding the parent PR's task) gets the rebase commands
// addressed to it, in its own inbox, once.
store_matrix!(
    an_unowned_upper_sends_the_commands_to_the_coordinator,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, None).await;
        let t7 = f.task_pr(7, None).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        for _ in 0..3 {
            f.run(true).await;
        }
        let inbox = f
            .store
            .inbox(
                axle::store::Recipient::Agent {
                    agent: f.owner.agent.id,
                    session: f.owner.session.id,
                },
                &axle::store::InboxFilter::default(),
                f.clock.now(),
            )
            .await
            .unwrap();
        let rebase: Vec<_> = inbox
            .iter()
            .filter(|i| {
                i.message.body.contains(
                    "git fetch origin && git rebase --onto origin/feat/6 origin/feat/5 feat/7",
                )
            })
            .collect();
        assert_eq!(rebase.len(), 1, "{inbox:?}");
        let m = &rebase[0].message;
        assert_eq!(m.to, Address::Agent(f.owner.agent.id));
        assert_eq!(m.task_id, Some(order.id));
        assert!(m.body.contains(&t7.to_string()), "{}", m.body);
        assert!(m.body.contains("git push --force-with-lease"), "{}", m.body);
        assert_eq!(f.done("wake_stack_order").await.len(), 1);
    }
);

// #7 closes and #6 is retargeted onto `main` by hand while the parent PR stays open: no
// sibling is on the parent's branch any more, so no live chain reaches the round. The
// pointer marks find it, and the open parent does not keep it alive: it is cancelled once.
store_matrix!(
    a_broken_set_under_an_open_parent_cancels_the_round,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, Some(&f.owner)).await;
        let t7 = f.task_pr(7, Some(&f.owner)).await;
        f.set(tp, t6, t7).await;
        f.run(true).await;
        let order = f.order(tp).await;
        f.observed(&snap(7, "feat/5", json!({"change": {"state": "closed"}})))
            .await;
        f.observed(&snap(6, "main", json!({}))).await;
        f.run(true).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Cancelled);
        assert_eq!(f.status(tp).await, TaskStatus::Claimed);
        f.run(true).await;
        assert_eq!(f.done("close_stack_order").await.len(), 1);
        assert_eq!(f.all_orders().await.len(), 1, "not asked again");
    }
);

impl Fx {
    /// The messages in `to`'s inbox whose body holds `text`.
    async fn inbox_with(&self, to: axle::store::Recipient, text: &str) -> Vec<Message> {
        self.store
            .inbox(to, &axle::store::InboxFilter::default(), self.clock.now())
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.message)
            .filter(|m| m.body.contains(text))
            .collect()
    }

    /// The human's Needs you messages whose body holds `text`.
    async fn needs_you_with(&self, text: &str) -> Vec<Message> {
        let (shown, _) = self
            .store
            .human_attention_split(
                50,
                &AttentionThresholds::all(Importance::Normal),
                self.clock.now(),
            )
            .await
            .unwrap();
        shown
            .into_iter()
            .filter(|m| m.body.contains(text))
            .collect()
    }

    fn coordinator(&self) -> axle::store::Recipient {
        axle::store::Recipient::Agent {
            agent: self.owner.agent.id,
            session: self.owner.session.id,
        }
    }
}

// No write credential, and the upper PR's task has no owner and the human created it: the
// `gh pr edit` note in its thread reaches nobody, so the coordinator (holding the parent PR's
// task) gets the command addressed to it, in its own inbox, once over several passes.
store_matrix!(
    an_unowned_upper_sends_the_retarget_command_to_the_coordinator,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, None).await;
        let t7 = f.task_pr(7, None).await;
        f.set(tp, t6, t7).await;
        f.run(false).await;
        let order = f.order(tp).await;
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        f.run(false).await;
        f.observed(&snap(
            7,
            "feat/5",
            json!({"change": {"commits": [{"sha": "head6", "authors": []}]}}),
        ))
        .await;
        for _ in 0..3 {
            f.run(false).await;
        }
        let got = f
            .inbox_with(f.coordinator(), "gh pr edit 7 --base feat/6")
            .await;
        assert_eq!(got.len(), 1, "{got:?}");
        let m = &got[0];
        assert_eq!(m.to, Address::Agent(f.owner.agent.id));
        assert_eq!(m.task_id, Some(order.id));
        assert_eq!(m.subject.as_deref(), Some("Retarget PR #7 onto PR #6"));
        assert!(m.body.contains(&t7.to_string()), "{}", m.body);
        assert_eq!(f.notes(t7, "Retarget PR #7 onto PR #6").await.len(), 1);
        assert_eq!(f.done("note_stack_order_retarget").await.len(), 1);
        assert!(f.patches().is_empty());
    }
);

// No write credential, an unowned upper PR task the human created, and an agent coordinator:
// after the rebase and the coordinator's manual retarget, GitHub shows #7 on feat/6 but in no
// stack. The round does not wait on stack registration (`stack_register`'s own note, which
// the coordinator never sees): it is done once every upper targets the lower branch.
store_matrix!(
    without_a_credential_the_round_completes_once_retargeted,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, Some(&f.owner)).await;
        let t6 = f.task_pr(6, None).await;
        let t7 = f.task_pr(7, None).await;
        f.set(tp, t6, t7).await;
        f.run(false).await;
        let order = f.order(tp).await;
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        f.run(false).await;
        let rebased = json!({"change": {"commits": [{"sha": "head6", "authors": []}]}});
        f.observed(&snap(7, "feat/5", rebased.clone())).await;
        f.run(false).await;
        f.run(false).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Open);
        // The coordinator runs `gh pr edit 7 --base feat/6`; no stack is registered.
        f.observed(&snap(7, "feat/6", rebased)).await;
        f.run(false).await;
        assert_eq!(f.status(order.id).await, TaskStatus::Done);
        f.run(false).await;
        assert_eq!(f.done("close_stack_order").await.len(), 1);
        assert!(f.patches().is_empty());
    }
);

// Nobody holds any of the tasks, so the human coordinates, and the human created the upper
// PR's task: neither the rebase nor the `gh pr edit` note in its thread reaches the human,
// so both go to the human (Needs you), addressed, in the ordering task's thread, once each.
store_matrix!(
    an_unowned_upper_sends_the_commands_to_the_human_coordinator,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let tp = f.task_pr(5, None).await;
        let t6 = f.task_pr(6, None).await;
        let t7 = f.task_pr(7, None).await;
        f.set(tp, t6, t7).await;
        f.run(false).await;
        let order = f.order(tp).await;
        assert_eq!(f.questions(order.id).await[0].to, Address::Human);
        f.reply(order.id, Actor::Human, "#6 at the bottom").await;
        for _ in 0..3 {
            f.run(false).await;
        }
        let rebase = f
            .needs_you_with(
                "git fetch origin && git rebase --onto origin/feat/6 origin/feat/5 feat/7",
            )
            .await;
        assert_eq!(rebase.len(), 1, "{rebase:?}");
        assert_eq!(rebase[0].to, Address::Human);
        assert_eq!(rebase[0].task_id, Some(order.id));
        assert!(
            rebase[0].body.contains(&t7.to_string()),
            "{}",
            rebase[0].body
        );
        f.observed(&snap(
            7,
            "feat/5",
            json!({"change": {"commits": [{"sha": "head6", "authors": []}]}}),
        ))
        .await;
        for _ in 0..3 {
            f.run(false).await;
        }
        let retarget = f.needs_you_with("gh pr edit 7 --base feat/6").await;
        assert_eq!(retarget.len(), 1, "{retarget:?}");
        assert_eq!(retarget[0].to, Address::Human);
        assert_eq!(retarget[0].task_id, Some(order.id));
        assert_eq!(
            f.needs_you_with("git rebase --onto origin/feat/6")
                .await
                .len(),
            1
        );
        assert_eq!(f.done("wake_stack_order").await.len(), 1);
        assert_eq!(f.done("note_stack_order_retarget").await.len(), 1);
    }
);
