//! Auto-merge acting (`delivery.auto_merge = on`) through a live rule pass against the
//! scripted GitHub stub: what it sends (a direct merge, an enqueue, a stack merge up to the
//! top cleared PR, nothing at all), what it refuses, and what it records.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::{
    Access, ChangedFile, Person, PrSnapshot, Review, StackMembership, StackView, Verdict,
};
use axle::delivery::engine::perform::ServicePerformer;
use axle::delivery::engine::registry::ActionHandlers;
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::delivery::github::credentials::ByPurpose;
use axle::domain::{
    DeliveryStage, MessageKind, PrState, ProjectId, SessionId, TaskEventKind, TaskId,
};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, Completion, NewTask};
use axle::settings::SettingScope;
use axle::store::{
    ActionMode, ActionOutcome, EngineAction, EngineActionFilter, SnapshotWrite, Store,
};
use common::github_stub::{GithubStub, RecordedRequest, StubResponse};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-13 9:00 UTC);
const UUID: &str = "00000000-0000-4000-8000-000000000358";

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

struct Fx {
    clock: Arc<TestClock>,
    stub: GithubStub,
    state: AppState,
    project: ProjectId,
    tasks: Vec<TaskId>,
}

/// One PR of a fixture: number, head branch, base branch, head.
type Pr<'a> = (i64, &'a str, &'a str, String);

/// Project `acme/web` with a delivering task per PR of `prs`, each PR's row at its head and
/// GitHub's `mergeable_state` `clean`.
async fn fx(store: Arc<dyn Store>, prs: &[Pr<'_>]) -> Fx {
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("r0k".into()),
        "AXL_GITHUB_MERGE_TOKEN" => Some("w0k".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config);
    let store = state.store.clone();
    let (tok, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: tok,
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
    let mut tasks = Vec::new();
    for (n, head_ref, base_ref, head) in prs {
        let t = state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        state.tasks.claim(&owner, t.id).await.unwrap();
        state
            .delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        state
            .tasks
            .complete(&owner, t.id, Completion::default())
            .await
            .unwrap();
        row(&state, *n, head_ref, base_ref, head, PrState::Open).await;
        tasks.push(t.id);
    }
    Fx {
        clock,
        stub,
        state,
        project: project.id,
        tasks,
    }
}

/// Axle's row of PR `n`.
async fn row(state: &AppState, n: i64, head_ref: &str, base_ref: &str, head: &str, st: PrState) {
    state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number: n,
                state: st,
                title: format!("PR {n}"),
                head_ref: head_ref.into(),
                head_sha: head.into(),
                base_ref: base_ref.into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            state.clock.now(),
        )
        .await
        .unwrap();
}

/// The engine's snapshot of PR `n`: open, CI passing, one low-risk file, a clean Codex review
/// on its head.
fn snap(n: i64, source: &str, target: &str, head: &str) -> PrSnapshot {
    let mut s: PrSnapshot = serde_json::from_value(json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": n, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": source, "target_branch": target, "default_branch": "main",
            "head_sha": head, "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": [], "complete": true},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-13T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    s.change.files = vec![ChangedFile {
        path: "docs/guide.md".into(),
        additions: 1,
        deletions: 0,
        change: "modified".into(),
        previous_path: None,
    }];
    s.reviews.items.push(Review {
        id: None,
        reviewer: Person {
            login: "chatgpt-codex-connector[bot]".into(),
            bot: true,
        },
        access: Access::None,
        verdict: Verdict::Commented,
        head_sha: Some(head.into()),
        submitted_at: Some(T0),
        comments: Some(0),
    });
    s
}

impl Fx {
    async fn store_snap(&self, s: &PrSnapshot) {
        let k = s.key();
        let json = s.to_json();
        self.state
            .store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &k,
                head_sha: &s.change.head_sha,
                base_sha: &s.change.base_sha,
                state: s.change.state.as_str(),
                draft: s.change.draft,
                ci: s.checks.rollup.as_str(),
                merge_state: s.change.merge_state.as_str(),
                patch_hash: None,
                snapshot: &json,
                credential: &s.observed_with,
                taken_at: self.state.clock.now(),
            })
            .await
            .unwrap();
    }

    async fn set(&self, scope: SettingScope, key: &str, v: Value) {
        axle::service::settings::set(&*self.state.store, self.state.clock.now(), scope, key, &v)
            .await
            .unwrap();
    }

    /// `delivery.auto_merge = mode` for the project, with docs low risk.
    async fn mode(&self, mode: &str) {
        let scope = SettingScope::Project(self.project);
        self.set(scope, "delivery.auto_merge", json!(mode)).await;
        self.set(
            scope,
            "delivery.auto_merge_tiers",
            json!({"high": ["src/store/**"], "low": ["docs/**"], "default": "high"}),
        )
        .await;
    }

    /// Now, as GitHub writes a queue entry's `enqueuedAt`: an entry Axle's request made
    /// moments ago.
    fn queued_at(&self) -> String {
        self.state
            .clock
            .now()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    }

    /// One live rule pass a minute after the last: every built-in rule acts, writes with the
    /// merge credential.
    async fn pass(&self) {
        self.pass_with(ActionHandlers::new()).await;
    }

    /// One pass as [`Fx::pass`], with Axle's pull-request label handler registered.
    async fn pass_with_labels(&self) {
        let handlers = ActionHandlers::new()
            .with(Arc::new(
                axle::delivery::engine::labels::PullRequestLabelHandler::new(
                    self.state.merger.clone().expect("a merge credential"),
                    self.state.store.clone(),
                    self.state.clock.clone(),
                ),
            ))
            .unwrap();
        self.pass_with(handlers).await;
    }

    async fn pass_with(&self, handlers: ActionHandlers) {
        self.clock.advance(time::Duration::minutes(1));
        let providers = self.state.github.clone().expect("a GitHub credential");
        let performer = Arc::new(ServicePerformer::new(
            self.state.delivery.clone(),
            self.state.merger.clone(),
            Arc::new(handlers),
        ));
        let log: LogSink = Arc::new(|_| {});
        RulePass::new(
            self.state.store.clone(),
            self.state.clock.clone(),
            "github.com".into(),
            Some(Arc::new(ByPurpose(providers))),
            Arc::new(Codex),
            log,
        )
        .with_live(performer)
        .run()
        .await;
    }

    /// GitHub's live PR `n` at `head`, its repository's merge methods.
    fn live(&self, n: i64, head: &str, mergeable_state: &str) {
        self.stub.get(
            &format!("/repos/acme/web/pulls/{n}"),
            vec![StubResponse::ok(live(n, head, mergeable_state))],
        );
        self.stub.get(
            "/repos/acme/web",
            vec![StubResponse::ok(json!({
                "allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": false
            }))],
        );
        self.stub.on(
            "POST",
            &format!("/repos/acme/web/issues/{n}/comments"),
            vec![StubResponse::json(201, json!({ "id": n }))],
        );
    }

    /// GitHub's live stack `number` holding PR `pr`: `members` bottom to top, each with
    /// whether it is merged.
    fn live_stack(&self, pr: i64, number: i64, members: &[(i64, bool)]) {
        let prs: Vec<Value> = members
            .iter()
            .map(|(n, merged)| {
                json!({
                    "number": n,
                    "state": if *merged { "closed" } else { "open" },
                    "merged_at": if *merged { Some("2026-12-13T09:00:00Z") } else { None },
                })
            })
            .collect();
        self.stub.get(
            &format!("/repos/acme/web/stacks?pull_request={pr}"),
            vec![StubResponse::ok(
                json!([{ "id": number, "number": number, "open": true, "pull_requests": prs }]),
            )],
        );
    }

    fn puts(&self) -> Vec<RecordedRequest> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "PUT")
            .collect()
    }

    /// The GraphQL `enqueuePullRequest` requests sent, as their variables.
    fn enqueues(&self) -> Vec<Value> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path_and_query == "/graphql")
            .filter(|r| r.body.contains("enqueuePullRequest"))
            .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["variables"].clone())
            .collect()
    }

    /// A merge queue on `main`, and GitHub's answer to an enqueue.
    fn queue(&self, enqueue: StubResponse) {
        self.stub.on(
            "POST",
            "/graphql",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"mergeQueue": {"id": "MQ_main"}}}
            }))],
        );
        self.stub
            .on_body("POST", "/graphql", "enqueuePullRequest", vec![enqueue]);
    }

    fn comments(&self, n: i64) -> Vec<String> {
        let path = format!("/repos/acme/web/issues/{n}/comments");
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path_and_query == path)
            .map(|r| {
                let v: Value = serde_json::from_str(&r.body).unwrap();
                v["body"].as_str().unwrap_or_default().to_string()
            })
            .collect()
    }

    async fn rows(&self, number: i64) -> Vec<EngineAction> {
        self.state
            .store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("auto_merge".into()),
                number: Some(number),
                ..Default::default()
            })
            .await
            .unwrap()
    }

    async fn newest(&self, number: i64) -> EngineAction {
        self.rows(number)
            .await
            .into_iter()
            .max_by_key(|r| (r.last_seen_at, r.first_seen_at))
            .expect("an auto_merge row")
    }

    async fn notes(&self, task: TaskId, subject: &str) -> Vec<String> {
        self.state
            .store
            .task_thread(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System && m.subject.as_deref() == Some(subject))
            .map(|m| m.body)
            .collect()
    }

    async fn events(&self, task: TaskId, kind: TaskEventKind) -> Vec<Value> {
        self.state
            .store
            .task_events(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .filter_map(|e| e.payload)
            .collect()
    }
}

fn live(n: i64, head: &str, mergeable_state: &str) -> Value {
    json!({
        "number": n, "state": "open", "title": "Change",
        "html_url": format!("https://github.com/acme/web/pull/{n}"),
        "merged_at": null, "merge_commit_sha": null,
        "head": { "ref": "feat", "sha": head },
        "base": { "ref": "main", "repo": { "default_branch": "main" } },
        "mergeable": mergeable_state == "clean", "mergeable_state": mergeable_state,
        "draft": false,
        "node_id": format!("PR_kwDOacme{n}"),
    })
}

/// GitHub's answer to an enqueue: queued at `position`.
fn enqueued(position: i64) -> StubResponse {
    StubResponse::ok(json!({
        "data": {"enqueuePullRequest": {"mergeQueueEntry": {
            "id": "MQE_1", "position": position, "state": "QUEUED"
        }}}
    }))
}

fn lone(head: &str) -> Vec<Pr<'static>> {
    vec![(9, "feat-a", "main", head.to_string())]
}

store_matrix!(off_by_default_and_shadow_send_nothing, |store: Arc<
    dyn Store,
>| async move {
    let head = sha('a');
    let f = fx(store, &lone(&head)).await;
    f.store_snap(&snap(9, "feat-a", "main", &head)).await;
    f.pass().await;
    assert!(f.stub.requests().is_empty(), "off: not even a read");
    assert_eq!(f.newest(9).await.reason, "delivery.auto_merge is off");
    f.mode("shadow").await;
    f.pass().await;
    assert!(f.stub.requests().is_empty(), "shadow: nothing sent");
    let r = f.newest(9).await;
    assert!(
        r.reason.starts_with("shadow: would merge #9 (up to #9)"),
        "{}",
        r.reason
    );
    assert_eq!(r.action_kind, None);
});

store_matrix!(
    on_merges_directly_once_per_head_and_records_the_audit,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": { "sha": "c".repeat(40) } }),
            )],
        );
        f.pass().await;
        let puts = f.puts();
        assert_eq!(puts.len(), 1, "one merge request");
        let body: Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(body["sha"], head.as_str(), "the head is pinned");
        assert_eq!(body["merge_method"], "merge");
        assert_eq!(body["merge_action"], "default");
        assert_eq!(puts[0].authorization.as_deref(), Some("Bearer w0k"));
        let row = f.newest(9).await;
        assert_eq!(row.action_kind.as_deref(), Some("merge_pr"));
        assert_eq!(
            (row.mode, row.outcome),
            (ActionMode::Live, ActionOutcome::Done),
            "{row:?}"
        );

        // The audit: a tagged comment on the PR, a note with the evidence, an event.
        let comments = f.comments(9);
        assert_eq!(comments.len(), 1);
        assert!(
            comments[0].starts_with("Merged by Axle's auto-merge at `aaaaaaa` (PR #9)"),
            "{}",
            comments[0]
        );
        assert!(
            comments[0].ends_with("<!-- axl:auto-merge -->"),
            "{}",
            comments[0]
        );
        let notes = f.notes(f.tasks[0], "PR #9 merged by auto-merge").await;
        assert_eq!(notes.len(), 1);
        let note = &notes[0];
        assert!(
            note.starts_with(
                "Auto-merge merged PR #9 with a merge commit, merge commit `cccccccccccc`."
            ),
            "{note}"
        );
        assert!(note.contains("- #9 at aaaaaaa: CI passing; clean Codex round on aaaaaaa; low risk (`docs/guide.md` ~ `docs/**`)"), "{note}");
        assert!(note.contains("Heads: #9 `aaaaaaa`."), "{note}");
        let events = f.events(f.tasks[0], TaskEventKind::AutoMerged).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["heads"], json!([head]));
        assert_eq!(events[0]["method"], "merge");

        // The same heads again (the snapshot has not seen the merge yet): no second request.
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "one attempt per head");
        assert_eq!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .len(),
            1
        );
    }
);

store_matrix!(
    on_enqueues_a_pr_blocked_only_by_a_merge_queue,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        let mut s = snap(9, "feat-a", "main", &head);
        s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
        f.store_snap(&s).await;
        f.live(9, &head, "blocked");
        f.queue(enqueued(2));
        f.pass().await;
        // A queue takes no merge parameters: no async request, a guarded GraphQL enqueue.
        assert!(
            f.puts().is_empty(),
            "no async merge request with parameters"
        );
        assert_eq!(
            f.enqueues(),
            [json!({ "id": "PR_kwDOacme9", "head": head })],
            "enqueued once, the head guarded"
        );
        let notes = f
            .notes(f.tasks[0], "PR #9 added to the merge queue by auto-merge")
            .await;
        assert_eq!(notes.len(), 1, "{:?}", f.newest(9).await);
        assert!(notes[0].contains(", at position 2"), "{}", notes[0]);
        assert!(
            notes[0].contains("with the merge queue's method"),
            "{}",
            notes[0]
        );
        let events = f.events(f.tasks[0], TaskEventKind::AutoQueued).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["method"], "queue");
        assert!(f.comments(9)[0].starts_with("Added to the merge queue by Axle's auto-merge"));
        // The request mark says the request queued it (a pause may take it back out).
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        let marks = f.state.store.engine_marks(&key).await.unwrap();
        let m = marks
            .iter()
            .find(|m| m.rule == "auto_merge_request")
            .unwrap();
        assert_eq!(m.detail["queued"], json!(true), "{:?}", m.detail);
    }
);

store_matrix!(
    a_queue_pending_enqueue_retries_on_a_later_decide_for_same_head,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        let mut s = snap(9, "feat-a", "main", &head);
        s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
        f.store_snap(&s).await;
        f.live(9, &head, "blocked");
        f.queue(StubResponse::ok(json!({
            "errors": [{"message": "Pull request was not added to the merge queue"}]
        })));
        f.pass().await;
        assert_eq!(f.enqueues().len(), 1);
        let row = f.newest(9).await;
        assert_eq!(row.error_class.as_deref(), Some("queue_pending"), "{row:?}");

        // Still blocked only by the queue: the same head is enqueued again, not given up.
        f.clock.advance(time::Duration::hours(2));
        f.queue(enqueued(1));
        f.store_snap(&s).await;
        f.pass().await;
        assert_eq!(f.enqueues().len(), 2);
        assert_eq!(f.newest(9).await.outcome, ActionOutcome::Done);
    }
);

store_matrix!(
    queue_pending_enqueue_stops_after_three_attempts_for_same_head,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        let mut s = snap(9, "feat-a", "main", &head);
        s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
        f.store_snap(&s).await;
        f.live(9, &head, "blocked");
        f.stub.on(
            "POST",
            "/graphql",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"mergeQueue": null}}
            }))],
        );
        for _ in 0..2 {
            f.pass().await;
            assert_eq!(f.newest(9).await.error_class.as_deref(), Some("not_ready"));
            f.clock.advance(time::Duration::hours(2));
            f.store_snap(&s).await;
        }
        for i in 0..3 {
            f.queue(StubResponse::ok(json!({
                "errors": [{"message": "Pull request was not added to the merge queue"}]
            })));
            f.pass().await;
            if i == 2 {
                break;
            }
            f.clock.advance(time::Duration::hours(2));
            f.store_snap(&s).await;
            if f.enqueues().len() == 1 {
                // A non-queue retry between refusals must preserve the queue-only count.
                f.stub.on(
                    "POST",
                    "/graphql",
                    vec![StubResponse::ok(json!({
                        "data": {"repository": {"mergeQueue": null}}
                    }))],
                );
                f.pass().await;
                assert_eq!(f.newest(9).await.error_class.as_deref(), Some("not_ready"));
                f.clock.advance(time::Duration::hours(2));
                f.store_snap(&s).await;
            }
        }
        assert_eq!(f.enqueues().len(), 3);
        let row = f.newest(9).await;
        assert_eq!(row.error_class.as_deref(), Some("queue_pending"), "{row:?}");
        assert!(
            row.reason
                .contains("gave up for now: after 3 queue attempts"),
            "{}",
            row.reason
        );
        f.store_snap(&s).await;
        f.pass().await;
        assert_eq!(
            f.enqueues().len(),
            3,
            "not retried at this head inside the cool-down"
        );
    }
);

/// GitHub's answer to an enqueue it refuses without a reason Axle knows.
fn unexplained() -> StubResponse {
    StubResponse::ok(json!({ "errors": [{"message": "Something went wrong"}] }))
}

/// PR 9 on a queue base, its enqueues answered by `answers` in turn.
async fn on_queue_base(store: Arc<dyn Store>, answers: Vec<StubResponse>) -> (Fx, PrSnapshot) {
    let head = sha('a');
    let f = fx(store, &lone(&head)).await;
    f.mode("on").await;
    let mut s = snap(9, "feat-a", "main", &head);
    s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
    f.store_snap(&s).await;
    f.live(9, &head, "blocked");
    f.stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"mergeQueue": {"id": "MQ_main"}}}
        }))],
    );
    f.stub
        .on_body("POST", "/graphql", "enqueuePullRequest", answers);
    (f, s)
}

store_matrix!(
    an_unexplained_enqueue_refusal_is_tried_again,
    |store: Arc<dyn Store>| async move {
        let (f, s) = on_queue_base(store, vec![unexplained(), unexplained(), enqueued(1)]).await;
        for i in 0..3 {
            if i > 0 {
                f.clock.advance(time::Duration::hours(2));
                f.store_snap(&s).await;
            }
            f.pass().await;
        }
        assert_eq!(f.enqueues().len(), 3);
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Done, "{row:?}");
        assert!(row.reason.contains("merge queue"), "{}", row.reason);
        let refused = f
            .rows(9)
            .await
            .into_iter()
            .filter(|r| r.error_class.as_deref() == Some("queue_pending"))
            .count();
        assert_eq!(refused, 2, "{:?}", f.rows(9).await);
    }
);

store_matrix!(
    a_given_up_merge_is_tried_again_after_the_cool_down,
    |store: Arc<dyn Store>| async move {
        let (f, s) = on_queue_base(store, vec![unexplained()]).await;
        for i in 0..3 {
            if i > 0 {
                f.clock.advance(time::Duration::hours(2));
                f.store_snap(&s).await;
            }
            f.pass().await;
        }
        assert_eq!(f.enqueues().len(), 3);
        let row = f.newest(9).await;
        assert!(
            row.reason
                .contains(axle::delivery::engine::execute::GAVE_UP_FOR_NOW),
            "{}",
            row.reason
        );
        // Ten minutes after giving up: inside the cool-down, nothing is sent.
        f.clock.advance(time::Duration::minutes(9));
        f.store_snap(&s).await;
        f.pass().await;
        assert_eq!(f.enqueues().len(), 3);
        let row = f.newest(9).await;
        assert!(row.reason.contains("next attempt at"), "{}", row.reason);
        // 31 minutes after: tried again at the same head.
        f.clock.advance(time::Duration::minutes(20));
        f.store_snap(&s).await;
        f.pass().await;
        let sent = f.enqueues();
        assert_eq!(sent.len(), 4, "{:?}", f.newest(9).await);
        assert_eq!(sent[3], json!({ "id": "PR_kwDOacme9", "head": sha('a') }));
    }
);

store_matrix!(a_block_without_a_merge_queue_is_refused, |store: Arc<
    dyn Store,
>| async move {
    let head = sha('a');
    let f = fx(store, &lone(&head)).await;
    f.mode("on").await;
    let mut s = snap(9, "feat-a", "main", &head);
    s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
    f.store_snap(&s).await;
    f.live(9, &head, "blocked");
    f.stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(
            json!({ "data": {"repository": {"mergeQueue": null}} }),
        )],
    );
    f.pass().await;
    assert!(f.puts().is_empty(), "branch rules block it: nothing sent");
    let row = f.newest(9).await;
    assert_eq!(row.outcome, ActionOutcome::Failed, "{row:?}");
    assert_eq!(row.error_class.as_deref(), Some("not_ready"));
    assert!(
        row.reason.contains("branch rules block the merge"),
        "{}",
        row.reason
    );
});

store_matrix!(
    a_reversible_failure_is_not_given_up_and_merges_once_it_clears,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        let mut s = snap(9, "feat-a", "main", &head);
        s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
        f.store_snap(&s).await;
        f.live(9, &head, "blocked");
        f.stub.on(
            "POST",
            "/graphql",
            vec![StubResponse::ok(
                json!({ "data": {"repository": {"mergeQueue": null}} }),
            )],
        );
        // Past the executor's attempt cap, each retry due (the backoff caps at an hour).
        let attempts = axle::delivery::engine::execute::MAX_SEND_ATTEMPTS + 2;
        for _ in 0..attempts {
            f.clock.advance(time::Duration::hours(2));
            f.store_snap(&s).await;
            f.pass().await;
        }
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Failed, "{row:?}");
        assert_eq!(row.error_class.as_deref(), Some("not_ready"));
        assert!(!row.reason.contains("gave up"), "{}", row.reason);
        assert!(
            row.reason.contains(&format!("attempt {attempts} failed")),
            "{}",
            row.reason
        );
        assert!(f.puts().is_empty());
        // GitHub reads it as ready now: the same head merges, no push needed.
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": { "sha": "c".repeat(40) } }),
            )],
        );
        f.clock.advance(time::Duration::hours(2));
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "{:?}", f.newest(9).await);
        assert_eq!(f.newest(9).await.outcome, ActionOutcome::Done);
    }
);

store_matrix!(
    a_moved_head_is_not_merged,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        // GitHub's head moved past the decision's.
        f.live(9, &sha('d'), "clean");
        f.pass().await;
        assert!(f.puts().is_empty());
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Skipped, "{row:?}");
        assert!(f.comments(9).is_empty());
    }
);

store_matrix!(a_release_pr_is_refused_and_noted_once, |store: Arc<
    dyn Store,
>| async move {
    let head = sha('a');
    let f = fx(store, &[(9, "release-plz-x", "main", head.clone())]).await;
    f.mode("on").await;
    f.store_snap(&snap(9, "release-plz-x", "main", &head)).await;
    f.pass().await;
    f.pass().await;
    assert!(f.puts().is_empty(), "a release PR is not merged");
    let notes = f.notes(f.tasks[0], "Auto-merge waits on PR #9").await;
    assert_eq!(notes.len(), 1, "one note per reason");
    assert!(notes[0].contains("is a release PR"), "{}", notes[0]);
    // Allowed: it merges.
    f.set(
        SettingScope::Project(f.project),
        "delivery.auto_merge_release_prs",
        json!(true),
    )
    .await;
    f.live(9, &head, "clean");
    f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::ok(
            json!({ "status": "merged", "details": {} }),
        )],
    );
    f.pass().await;
    assert_eq!(f.puts().len(), 1);
});

store_matrix!(
    an_existing_request_409_is_read_and_recorded,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            409,
            json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
        )],
    );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": { "sha": "e".repeat(40) } }),
            )],
        );
        f.pass().await;
        assert_eq!(f.puts().len(), 1);
        assert_eq!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .len(),
            1
        );
        assert_eq!(f.newest(9).await.outcome, ActionOutcome::Done);
    }
);

store_matrix!(
    a_registered_stack_merges_up_to_its_top_in_one_request,
    |store: Arc<dyn Store>| async move {
        let (a, b) = (sha('a'), sha('b'));
        let f = fx(
            store,
            &[
                (9, "feat-a", "main", a.clone()),
                (10, "feat-b", "feat-a", b.clone()),
            ],
        )
        .await;
        f.mode("on").await;
        let membership = |position| StackView {
            read_at: T0,
            since: None,
            membership: Some(StackMembership {
                number: 42,
                position,
                size: 2,
                open: true,
                members: vec![9, 10],
            }),
        };
        let mut bottom = snap(9, "feat-a", "main", &a);
        bottom.stack = Some(membership(1));
        let mut top = snap(10, "feat-b", "feat-a", &b);
        top.stack = Some(membership(2));
        f.store_snap(&bottom).await;
        f.store_snap(&top).await;
        f.live(9, &a, "clean");
        f.live(10, &b, "clean");
        f.live_stack(10, 42, &[(9, false), (10, false)]);
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/10/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": {} }),
            )],
        );
        f.pass().await;
        let puts = f.puts();
        assert_eq!(puts.len(), 1, "one request for the whole run");
        assert_eq!(
            puts[0].path_and_query,
            "/repos/acme/web/pulls/10/merge-async"
        );
        let body: Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(body["sha"], b.as_str());
        let row = f.newest(9).await;
        assert_eq!(row.action_kind.as_deref(), Some("merge_stack"), "{row:?}");
        assert_eq!(row.outcome, ActionOutcome::Done, "{row:?}");
        // Both PRs carry the comment; the bottom's task has the note with the range.
        assert_eq!(f.comments(9).len(), 1);
        assert_eq!(f.comments(10).len(), 1);
        let notes = f
            .notes(f.tasks[0], "PRs #9, #10 merged by auto-merge")
            .await;
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("#9, #10 (up to #10, one GitHub stack request)"),
            "{}",
            notes[0]
        );
        assert!(
            notes[0].contains("Heads: #9 `aaaaaaa`, #10 `bbbbbbb`."),
            "{}",
            notes[0]
        );
        // #10 is covered by #9's decision.
        let child = f.newest(10).await;
        assert!(
            child.reason.contains("covered by PR #9"),
            "{}",
            child.reason
        );
    }
);

store_matrix!(
    a_stack_that_changed_since_the_snapshot_is_not_merged,
    |store: Arc<dyn Store>| async move {
        let (a, b) = (sha('a'), sha('b'));
        let f = fx(
            store,
            &[
                (9, "feat-a", "main", a.clone()),
                (10, "feat-b", "feat-a", b.clone()),
            ],
        )
        .await;
        f.mode("on").await;
        let membership = |position| StackView {
            read_at: T0,
            since: None,
            membership: Some(StackMembership {
                number: 42,
                position,
                size: 2,
                open: true,
                members: vec![9, 10],
            }),
        };
        let mut bottom = snap(9, "feat-a", "main", &a);
        bottom.stack = Some(membership(1));
        let mut top = snap(10, "feat-b", "feat-a", &b);
        top.stack = Some(membership(2));
        f.store_snap(&bottom).await;
        f.store_snap(&top).await;
        f.live(9, &a, "clean");
        f.live(10, &b, "clean");
        // GitHub's stack now holds #8, open and unchecked, below #9: a request on #10 would
        // merge it too.
        f.live_stack(10, 42, &[(8, false), (9, false), (10, false)]);
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/10/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": {} }),
            )],
        );
        f.pass().await;
        assert!(f.puts().is_empty(), "nothing is sent");
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Failed, "{row:?}");
        assert_eq!(row.error_class.as_deref(), Some("stack_changed"));
        assert!(
            row.reason.contains("now merges #8, #9, #10 with PR #10"),
            "{}",
            row.reason
        );
        // #8 merged: the same run merges on the retry.
        f.live_stack(10, 42, &[(8, true), (9, false), (10, false)]);
        f.clock.advance(time::Duration::minutes(5));
        f.store_snap(&bottom).await;
        f.store_snap(&top).await;
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "{:?}", f.newest(9).await);
    }
);

store_matrix!(
    a_lone_pr_with_an_unmerged_pr_below_it_on_github_is_not_merged,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.live_stack(9, 42, &[(8, false), (9, false)]);
        f.pass().await;
        assert!(f.puts().is_empty());
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("stack_changed")
        );
    }
);

store_matrix!(
    a_manual_merge_after_an_unsent_attempt_is_not_auto_merges,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        let mut s = snap(9, "feat-a", "main", &head);
        s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
        f.store_snap(&s).await;
        f.live(9, &head, "blocked");
        f.stub.on(
            "POST",
            "/graphql",
            vec![StubResponse::ok(
                json!({ "data": {"repository": {"mergeQueue": null}} }),
            )],
        );
        // Attempt 1 is refused before a request is sent.
        f.pass().await;
        assert_eq!(f.newest(9).await.error_class.as_deref(), Some("not_ready"));
        // Someone merges it by hand at the same head; the retry reads it merged.
        let mut merged = live(9, &head, "clean");
        merged["state"] = json!("closed");
        merged["merged_at"] = json!("2026-12-13T09:30:00Z");
        merged["merge_commit_sha"] = json!("c".repeat(40));
        f.stub
            .get("/repos/acme/web/pulls/9", vec![StubResponse::ok(merged)]);
        f.clock.advance(time::Duration::minutes(5));
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.pass().await;
        assert!(f.puts().is_empty());
        assert!(f.comments(9).is_empty(), "no auto-merge comment");
        assert!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .is_empty()
        );
        assert!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged)
                .await
                .is_empty()
        );
    }
);

store_matrix!(
    an_unregistered_chain_merges_the_next_pr_once_the_lower_lands,
    |store: Arc<dyn Store>| async move {
        let (a, b) = (sha('a'), sha('b'));
        let f = fx(
            store,
            &[
                (9, "feat-a", "main", a.clone()),
                (10, "feat-b", "feat-a", b.clone()),
            ],
        )
        .await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &a)).await;
        f.store_snap(&snap(10, "feat-b", "feat-a", &b)).await;
        f.live(9, &a, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": {} }),
            )],
        );
        f.pass().await;
        let puts = f.puts();
        assert_eq!(puts.len(), 1);
        assert_eq!(
            puts[0].path_and_query,
            "/repos/acme/web/pulls/9/merge-async"
        );
        let child = f.newest(10).await;
        assert!(
            child.reason.contains("merges once PR #9 lands"),
            "{}",
            child.reason
        );

        // #9 lands; #10 is retargeted onto main with the same head (and so the same review).
        let mut merged = snap(9, "feat-a", "main", &a);
        merged.change.state = serde_json::from_value(json!("merged")).unwrap();
        merged.change.merge_commit_sha = Some(sha('f'));
        f.store_snap(&merged).await;
        row(&f.state, 9, "feat-a", "main", &a, PrState::Merged).await;
        f.store_snap(&snap(10, "feat-b", "main", &b)).await;
        row(&f.state, 10, "feat-b", "main", &b, PrState::Open).await;
        f.live(10, &b, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/10/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": {} }),
            )],
        );
        f.pass().await;
        let puts = f.puts();
        assert_eq!(puts.len(), 2, "{puts:?}");
        assert_eq!(
            puts[1].path_and_query,
            "/repos/acme/web/pulls/10/merge-async"
        );
        let body: Value = serde_json::from_str(&puts[1].body).unwrap();
        assert_eq!(body["sha"], b.as_str());
        assert_eq!(
            f.notes(f.tasks[1], "PR #10 merged by auto-merge")
                .await
                .len(),
            1
        );
    }
);

store_matrix!(
    a_request_still_pending_is_read_again_until_it_ends,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        let accepted = json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } });
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![
                StubResponse::json(202, accepted.clone()),
                StubResponse::json(409, accepted),
            ],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![
                StubResponse::ok(json!({ "status": "pending" })),
                StubResponse::ok(json!({ "status": "merged", "details": {} })),
            ],
        );
        f.pass().await;
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Failed, "{row:?}");
        assert_eq!(row.error_class.as_deref(), Some("merge_pending"));
        assert!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .is_empty()
        );
        // After the backoff, the retry reads the same request's result first: finished.
        f.clock.advance(time::Duration::minutes(2));
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "the retry sends no second request");
        assert_eq!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .len(),
            1
        );
        assert_eq!(f.newest(9).await.outcome, ActionOutcome::Done);
    }
);

store_matrix!(
    a_stack_member_turned_draft_stops_the_stack_merge,
    |store: Arc<dyn Store>| async move {
        let (a, b) = (sha('a'), sha('b'));
        let f = fx(
            store,
            &[
                (9, "feat-a", "main", a.clone()),
                (10, "feat-b", "feat-a", b.clone()),
            ],
        )
        .await;
        f.mode("on").await;
        let membership = |position| StackView {
            read_at: T0,
            since: None,
            membership: Some(StackMembership {
                number: 42,
                position,
                size: 2,
                open: true,
                members: vec![9, 10],
            }),
        };
        let mut bottom = snap(9, "feat-a", "main", &a);
        bottom.stack = Some(membership(1));
        let mut top = snap(10, "feat-b", "feat-a", &b);
        top.stack = Some(membership(2));
        f.store_snap(&bottom).await;
        f.store_snap(&top).await;
        // GitHub reads #9 as a draft now, which the snapshot has not seen.
        let mut draft = live(9, &a, "draft");
        draft["draft"] = json!(true);
        f.stub
            .get("/repos/acme/web/pulls/9", vec![StubResponse::ok(draft)]);
        f.live(10, &b, "clean");
        f.pass().await;
        assert!(f.puts().is_empty(), "nothing merges past a draft");
        let row = f.newest(9).await;
        // A draft can be undone without a push: tried again later, not skipped for good.
        assert_eq!(row.outcome, ActionOutcome::Failed, "{row:?}");
        assert_eq!(row.error_class.as_deref(), Some("not_ready"));
        assert!(
            row.reason.contains("PR #9 is a draft now"),
            "{}",
            row.reason
        );
    }
);

store_matrix!(
    a_retry_that_finds_the_merge_done_records_its_audit,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            202,
            json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
        )],
    );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("merge_pending")
        );
        // GitHub finished the request before the retry.
        let mut merged = live(9, &head, "clean");
        merged["state"] = json!("closed");
        merged["merged_at"] = json!("2026-12-13T09:02:00Z");
        merged["merge_commit_sha"] = json!("e".repeat(40));
        f.stub
            .get("/repos/acme/web/pulls/9", vec![StubResponse::ok(merged)]);
        f.clock.advance(time::Duration::minutes(2));
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "no second request");
        let notes = f.notes(f.tasks[0], "PR #9 merged by auto-merge").await;
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("with the method GitHub took, merge commit `eeeeeeeeeeee`"),
            "{}",
            notes[0]
        );
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged).await.len(),
            1
        );
        assert_eq!(f.comments(9).len(), 1);
    }
);

store_matrix!(
    a_merge_the_observer_sees_first_still_gets_its_audit,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            202,
            json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
        )],
    );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("merge_pending")
        );
        assert!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .is_empty()
        );
        // GitHub finished it, and the observer read the merge before the next pass.
        let mut merged = snap(9, "feat-a", "main", &head);
        merged.change.state = serde_json::from_value(json!("merged")).unwrap();
        merged.change.merge_commit_sha = Some(sha('e'));
        f.store_snap(&merged).await;
        row(&f.state, 9, "feat-a", "main", &head, PrState::Merged).await;
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "no second request");
        let notes = f.notes(f.tasks[0], "PR #9 merged by auto-merge").await;
        assert_eq!(notes.len(), 1, "{:?}", f.rows(9).await);
        assert!(
            notes[0].contains("merge commit `eeeeeeeeeeee`")
                && notes[0].contains("- #9 at aaaaaaa"),
            "{}",
            notes[0]
        );
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged).await.len(),
            1
        );
        assert_eq!(f.comments(9).len(), 1);
        // Recorded once.
        f.pass().await;
        assert_eq!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .len(),
            1
        );
        assert_eq!(f.comments(9).len(), 1);
    }
);

store_matrix!(
    a_retry_that_fails_before_sending_keeps_the_pending_request,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            202,
            json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
        )],
    );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("merge_pending")
        );
        // The retry cannot read the earlier request's result: nothing is sent, and the
        // earlier request (still pending at GitHub) is not taken as refused.
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::json(500, json!({ "message": "boom" }))],
        );
        f.clock.advance(time::Duration::minutes(2));
        f.pass().await;
        let retry = f.newest(9).await;
        assert_eq!(retry.outcome, ActionOutcome::Failed, "{retry:?}");
        assert_ne!(retry.error_class.as_deref(), Some("merge_pending"));
        assert_eq!(f.puts().len(), 1, "the failed retry sends nothing");
        // GitHub finished the earlier request; the observer reads the merge.
        let mut merged = snap(9, "feat-a", "main", &head);
        merged.change.state = serde_json::from_value(json!("merged")).unwrap();
        merged.change.merge_commit_sha = Some(sha('e'));
        f.store_snap(&merged).await;
        row(&f.state, 9, "feat-a", "main", &head, PrState::Merged).await;
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "no second request");
        let notes = f.notes(f.tasks[0], "PR #9 merged by auto-merge").await;
        assert_eq!(notes.len(), 1, "{:?}", f.rows(9).await);
        assert!(
            notes[0].contains("merge commit `eeeeeeeeeeee`"),
            "{}",
            notes[0]
        );
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged).await.len(),
            1
        );
        assert_eq!(f.comments(9).len(), 1);
    }
);

store_matrix!(
    an_existing_request_counts_only_at_the_decided_head,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        // GitHub's existing request is for another head: not auto-merge's.
        f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            409,
            json!({ "uuid": UUID, "details": { "merge_method": "squash", "expected_head_sha": sha('b') } }),
        )],
    );
        f.pass().await;
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Skipped, "{row:?}");
        assert!(row.reason.contains("not auto-merge's"), "{}", row.reason);
        assert!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .is_empty()
        );
        assert!(f.comments(9).is_empty());
        assert!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged)
                .await
                .is_empty()
        );
    }
);

store_matrix!(
    an_existing_request_at_the_head_records_githubs_method,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            409,
            json!({ "uuid": UUID, "details": { "merge_method": "squash", "expected_head_sha": head } }),
        )],
    );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": {} }),
            )],
        );
        f.pass().await;
        let notes = f.notes(f.tasks[0], "PR #9 merged by auto-merge").await;
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("PR #9 with squash"), "{}", notes[0]);
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged).await[0]["method"],
            "squash"
        );
    }
);

store_matrix!(
    a_recovered_stack_audit_goes_to_the_bottoms_task,
    |store: Arc<dyn Store>| async move {
        let (a, b) = (sha('a'), sha('b'));
        let f = fx(
            store,
            &[
                (9, "feat-a", "main", a.clone()),
                (10, "feat-b", "feat-a", b.clone()),
            ],
        )
        .await;
        f.mode("on").await;
        let membership = |position| StackView {
            read_at: T0,
            since: None,
            membership: Some(StackMembership {
                number: 42,
                position,
                size: 2,
                open: true,
                members: vec![9, 10],
            }),
        };
        let mut bottom = snap(9, "feat-a", "main", &a);
        bottom.stack = Some(membership(1));
        let mut top = snap(10, "feat-b", "feat-a", &b);
        top.stack = Some(membership(2));
        f.store_snap(&bottom).await;
        f.store_snap(&top).await;
        f.live(9, &a, "clean");
        f.live(10, &b, "clean");
        f.live_stack(10, 42, &[(9, false), (10, false)]);
        f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/10/merge-async",
        vec![StubResponse::json(
            202,
            json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": b } }),
        )],
    );
        f.stub.get(
            &format!("/repos/acme/web/pulls/10/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("merge_pending")
        );
        // Both landed; the observer saw it before the next pass.
        for (n, src, dst, h, mut s) in [
            (9, "feat-a", "main", &a, bottom),
            (10, "feat-b", "feat-a", &b, top),
        ] {
            s.change.state = serde_json::from_value(json!("merged")).unwrap();
            s.change.merge_commit_sha = Some(sha('e'));
            f.store_snap(&s).await;
            row(&f.state, n, src, dst, h, PrState::Merged).await;
        }
        f.pass().await;
        assert_eq!(
            f.notes(f.tasks[0], "PRs #9, #10 merged by auto-merge")
                .await
                .len(),
            1,
            "the bottom's task, where the merge was decided"
        );
        assert!(
            f.notes(f.tasks[1], "PRs #9, #10 merged by auto-merge")
                .await
                .is_empty()
        );
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged).await.len(),
            1
        );
    }
);

store_matrix!(
    an_unfinished_stack_request_keeps_its_run_when_the_top_decides_alone,
    |store: Arc<dyn Store>| async move {
        let (a, b) = (sha('a'), sha('b'));
        let f = fx(
            store,
            &[
                (9, "feat-a", "main", a.clone()),
                (10, "feat-b", "main", b.clone()),
            ],
        )
        .await;
        f.mode("on").await;
        // The stack request #9..#10, decided on #9's task, is unfinished on #10's head.
        let top = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 10,
        };
        let detail = json!({"up_to": 10, "heads": [[9, a], [10, b]], "evidence": [], "stack": true,
                        "task": f.tasks[0].to_string(), "audited": false});
        f.state
            .store
            .put_engine_mark(&axle::store::EngineMarkWrite {
                key: &top,
                head_sha: &b,
                rule: "auto_merge_request",
                detail: &detail,
                now: T0,
            })
            .await
            .unwrap();
        // #9 merged; #10, retargeted onto main with the same head, decides alone.
        let mut bottom = snap(9, "feat-a", "main", &a);
        bottom.change.state = serde_json::from_value(json!("merged")).unwrap();
        f.store_snap(&bottom).await;
        row(&f.state, 9, "feat-a", "main", &a, PrState::Merged).await;
        f.store_snap(&snap(10, "feat-b", "main", &b)).await;
        f.live(10, &b, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/10/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": {} }),
            )],
        );
        f.pass().await;
        assert_eq!(f.puts().len(), 1);
        assert!(
            f.notes(f.tasks[1], "PR #10 merged by auto-merge")
                .await
                .is_empty(),
            "not a lone run"
        );
        // The observer sees #10 merged: the original run's audit, on its task.
        let mut merged = snap(10, "feat-b", "main", &b);
        merged.change.state = serde_json::from_value(json!("merged")).unwrap();
        f.store_snap(&merged).await;
        row(&f.state, 10, "feat-b", "main", &b, PrState::Merged).await;
        f.pass().await;
        assert_eq!(
            f.notes(f.tasks[0], "PRs #9, #10 merged by auto-merge")
                .await
                .len(),
            1
        );
        let marks = f.state.store.engine_marks(&top).await.unwrap();
        let m = marks
            .iter()
            .find(|m| m.rule == "auto_merge_request")
            .unwrap();
        assert_eq!(
            m.detail["heads"].as_array().unwrap().len(),
            2,
            "the original run"
        );
        assert_eq!(m.detail["audited"], json!(true));
    }
);

store_matrix!(
    a_lone_retry_that_finds_the_stack_merged_leaves_the_audit_to_the_stack_request,
    |store: Arc<dyn Store>| async move {
        let (a, b) = (sha('a'), sha('b'));
        let f = fx(
            store,
            &[
                (9, "feat-a", "main", a.clone()),
                (10, "feat-b", "main", b.clone()),
            ],
        )
        .await;
        f.mode("on").await;
        // The stack request #9..#10, decided on #9's task, is unfinished on #10's head.
        let top = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 10,
        };
        let detail = json!({"up_to": 10, "heads": [[9, a], [10, b]], "evidence": ["#9 evidence"],
                        "stack": true, "task": f.tasks[0].to_string(), "audited": false});
        f.state
            .store
            .put_engine_mark(&axle::store::EngineMarkWrite {
                key: &top,
                head_sha: &b,
                rule: "auto_merge_request",
                detail: &detail,
                now: T0,
            })
            .await
            .unwrap();
        // #9 merged first; #10, retargeted onto main at the same head, decides alone, and
        // GitHub answers its request with one still pending.
        f.live(9, &a, "clean");
        let mut bottom = snap(9, "feat-a", "main", &a);
        bottom.change.state = serde_json::from_value(json!("merged")).unwrap();
        f.store_snap(&bottom).await;
        row(&f.state, 9, "feat-a", "main", &a, PrState::Merged).await;
        f.store_snap(&snap(10, "feat-b", "main", &b)).await;
        f.live(10, &b, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/10/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": b } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/10/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        assert_eq!(
            f.newest(10).await.error_class.as_deref(),
            Some("merge_pending")
        );
        // GitHub finishes before the observer reads it: the retry reads #10 merged live.
        let mut merged_live = live(10, &b, "clean");
        merged_live["state"] = json!("closed");
        merged_live["merged_at"] = json!("2026-12-13T09:30:00Z");
        merged_live["merge_commit_sha"] = json!("e".repeat(40));
        f.stub.get(
            "/repos/acme/web/pulls/10",
            vec![StubResponse::ok(merged_live)],
        );
        f.clock.advance(time::Duration::minutes(5));
        f.store_snap(&snap(10, "feat-b", "main", &b)).await;
        f.pass().await;
        assert!(
            f.notes(f.tasks[1], "PR #10 merged by auto-merge")
                .await
                .is_empty(),
            "not recorded as a lone run"
        );
        let marks = f.state.store.engine_marks(&top).await.unwrap();
        let m = marks
            .iter()
            .find(|m| m.rule == "auto_merge_request")
            .unwrap();
        assert_eq!(
            m.detail["audited"],
            json!(false),
            "the stack request stays open"
        );
        // The observer reads the merge: the original run's audit, on #9's task.
        let mut merged = snap(10, "feat-b", "main", &b);
        merged.change.state = serde_json::from_value(json!("merged")).unwrap();
        f.store_snap(&merged).await;
        row(&f.state, 10, "feat-b", "main", &b, PrState::Merged).await;
        f.pass().await;
        let notes = f
            .notes(f.tasks[0], "PRs #9, #10 merged by auto-merge")
            .await;
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("#9 evidence"), "{}", notes[0]);
        assert_eq!(f.comments(9).len(), 1, "the bottom's comment");
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoMerged).await.len(),
            1
        );
        let marks = f.state.store.engine_marks(&top).await.unwrap();
        let m = marks
            .iter()
            .find(|m| m.rule == "auto_merge_request")
            .unwrap();
        assert_eq!(m.detail["audited"], json!(true));
    }
);

store_matrix!(
    a_recovered_enqueue_after_a_push_gets_its_own_audit,
    |store: Arc<dyn Store>| async move {
        const SUBJECT: &str = "PR #9 added to the merge queue by auto-merge";
        let a = sha('a');
        let b = sha('b');
        let f = fx(store, &lone(&a)).await;
        f.mode("on").await;
        let blocked = |head: &str| {
            let mut s = snap(9, "feat-a", "main", head);
            s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
            s
        };
        f.store_snap(&blocked(&a)).await;
        f.live(9, &a, "blocked");
        f.queue(enqueued(2));
        f.pass().await;
        assert_eq!(f.notes(f.tasks[0], SUBJECT).await.len(), 1, "audited at A");

        // Removed from the queue, a push to B, and a second enqueue whose answer is lost.
        f.store_snap(&blocked(&b)).await;
        row(&f.state, 9, "feat-a", "main", &b, PrState::Open).await;
        f.live(9, &b, "blocked");
        f.queue(StubResponse::status(502));
        f.pass().await;
        assert_eq!(f.enqueues().len(), 2, "{:?}", f.rows(9).await);
        assert_eq!(f.notes(f.tasks[0], SUBJECT).await.len(), 1);

        // The observer reads B in the queue before the next pass: the recovery audits B.
        let mut queued = blocked(&b);
        queued.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": { "state": "queued", "position": 1, "enqueued_at": f.queued_at() }
            }))
            .unwrap(),
        );
        f.store_snap(&queued).await;
        f.pass().await;
        assert_eq!(f.enqueues().len(), 2, "no third request");
        assert!(f.puts().is_empty());
        let notes = f.notes(f.tasks[0], SUBJECT).await;
        assert_eq!(notes.len(), 2, "{:?}", f.rows(9).await);
        assert!(notes[0].contains("Heads: #9 `aaaaaaa`."), "{}", notes[0]);
        assert!(notes[1].contains("Heads: #9 `bbbbbbb`."), "{}", notes[1]);
        let events = f.events(f.tasks[0], TaskEventKind::AutoQueued).await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["heads"], json!([b]));
    }
);

store_matrix!(
    a_pause_written_after_the_decision_defers_the_merge,
    |store: Arc<dyn Store>| async move {
        use axle::service::delivery::auto_merge::{AutoMergeRequest, MergeEffect};
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.live(9, &head, "clean");
        let task = f.state.store.get_task(f.tasks[0]).await.unwrap().unwrap();
        let pr = f.state.store.task_prs(&[task.id]).await.unwrap().remove(0);
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        // Paused between the decision and its send.
        f.state
            .delivery
            .set_auto_merge_paused(f.state.merger.as_deref(), &task, &pr, &key, true)
            .await
            .unwrap();
        let heads = vec![(9, head.clone())];
        let req = AutoMergeRequest {
            key: &key,
            up_to: 9,
            heads: &heads,
            evidence: &[],
            stack: false,
            since: None,
            origin: Some(task.id),
            owner: false,
            owner_intent: None,
        };
        let client = f.state.merger.clone().unwrap();
        let e = f
            .state
            .delivery
            .engine_auto_merge(&client, &task, &pr, &req)
            .await;
        assert!(
            matches!(e, MergeEffect::Deferred(ref why) if why.contains("paused")),
            "{e:?}"
        );
        assert!(f.puts().is_empty(), "nothing sent while paused");
    }
);

store_matrix!(
    a_pause_that_misses_an_accepted_request_takes_it_back_out_once_queued,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("merge_pending")
        );
        // Paused while GitHub still processes the request: its queue is empty yet, so the
        // pause has nothing to take out.
        f.stub.on_body(
            "POST",
            "/graphql",
            "mergeQueueEntry { state",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
            }))],
        );
        f.stub.on_body(
            "POST",
            "/graphql",
            "dequeuePullRequest",
            vec![StubResponse::ok(json!({
                "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
            }))],
        );
        let task = f.state.store.get_task(f.tasks[0]).await.unwrap().unwrap();
        let pr = f.state.store.task_prs(&[task.id]).await.unwrap().remove(0);
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        f.state
            .delivery
            .set_auto_merge_paused(f.state.merger.as_deref(), &task, &pr, &key, true)
            .await
            .unwrap();
        let dequeues = || {
            f.stub
                .requests()
                .iter()
                .filter(|r| r.body.contains("dequeuePullRequest"))
                .count()
        };
        assert_eq!(dequeues(), 0);
        // GitHub then queues it, and the observer reads that.
        let mut queued = snap(9, "feat-a", "main", &head);
        queued.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": { "state": "queued", "position": 1, "enqueued_at": f.queued_at() }
            }))
            .unwrap(),
        );
        f.store_snap(&queued).await;
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "no second request");
        assert_eq!(
            dequeues(),
            1,
            "the paused PR is taken back out of the queue"
        );
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoQueued).await.len(),
            1,
            "what auto-merge did is still recorded"
        );
        let marks = f.state.store.engine_marks(&key).await.unwrap();
        let pause = marks
            .iter()
            .find(|m| m.rule == axle::delivery::engine::decide::auto_merge::PAUSE_MARK_RULE)
            .unwrap();
        assert_eq!(pause.detail["paused"], json!(true));
        assert_eq!(pause.detail["dequeued_head"], json!(head));
    }
);

store_matrix!(
    a_failed_dequeue_after_a_racing_pause_is_tried_again,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        f.stub.on_body(
            "POST",
            "/graphql",
            "mergeQueueEntry { state",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
            }))],
        );
        // The first dequeue fails; the next one goes through.
        f.stub.on_body(
            "POST",
            "/graphql",
            "dequeuePullRequest",
            vec![
                StubResponse::status(502),
                StubResponse::ok(json!({
                    "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
                })),
            ],
        );
        let task = f.state.store.get_task(f.tasks[0]).await.unwrap().unwrap();
        let pr = f.state.store.task_prs(&[task.id]).await.unwrap().remove(0);
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        f.state
            .delivery
            .set_auto_merge_paused(f.state.merger.as_deref(), &task, &pr, &key, true)
            .await
            .unwrap();
        let dequeues = || {
            f.stub
                .requests()
                .iter()
                .filter(|r| r.body.contains("dequeuePullRequest"))
                .count()
        };
        let mut queued = snap(9, "feat-a", "main", &head);
        queued.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": { "state": "queued", "position": 1, "enqueued_at": f.queued_at() }
            }))
            .unwrap(),
        );
        f.store_snap(&queued).await;
        f.pass().await;
        assert_eq!(dequeues(), 1);
        let row = f.newest(9).await;
        assert_eq!(
            row.error_class.as_deref(),
            Some("dequeue_failed"),
            "{row:?}"
        );
        // Still queued on the next due pass: the dequeue is tried again, the audit not
        // written twice.
        f.clock.advance(time::Duration::minutes(5));
        f.store_snap(&queued).await;
        f.pass().await;
        assert_eq!(dequeues(), 2, "{:?}", f.newest(9).await);
        assert_eq!(f.puts().len(), 1, "no second merge request");
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoQueued).await.len(),
            1
        );
        let marks = f.state.store.engine_marks(&key).await.unwrap();
        let pause = marks
            .iter()
            .find(|m| m.rule == axle::delivery::engine::decide::auto_merge::PAUSE_MARK_RULE)
            .unwrap();
        assert_eq!(pause.detail["dequeued_head"], json!(head));
    }
);

store_matrix!(
    a_resume_while_a_dequeue_is_recorded_stays_resumed,
    |store: Arc<dyn Store>| async move {
        use common::pausing_store::PausingStore;
        let head = sha('a');
        let held = PausingStore::new(store);
        let f = fx(held.clone(), &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        f.pass().await;
        f.stub.on_body(
            "POST",
            "/graphql",
            "mergeQueueEntry { state",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
            }))],
        );
        f.stub.on_body(
            "POST",
            "/graphql",
            "dequeuePullRequest",
            vec![StubResponse::ok(json!({
                "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
            }))],
        );
        let task = f.state.store.get_task(f.tasks[0]).await.unwrap().unwrap();
        let pr = f.state.store.task_prs(&[task.id]).await.unwrap().remove(0);
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        // A pause racing the request; GitHub then queues the PR.
        f.state
            .delivery
            .set_auto_merge_paused(f.state.merger.as_deref(), &task, &pr, &key, true)
            .await
            .unwrap();
        let mut queued = snap(9, "feat-a", "main", &head);
        queued.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": { "state": "queued", "position": 1, "enqueued_at": f.queued_at() }
            }))
            .unwrap(),
        );
        f.store_snap(&queued).await;
        // The audit takes the PR back out; its record of that dequeue is held while the
        // owner resumes auto-merge on the PR.
        let mut hold = held.pause_at("merge_engine_mark");
        let resume = async {
            hold.reached().await;
            f.state
                .delivery
                .set_auto_merge_paused(f.state.merger.as_deref(), &task, &pr, &key, false)
                .await
                .unwrap();
            hold.resume();
        };
        tokio::join!(f.pass(), resume);
        // The dequeue is recorded, and the resume is not undone by a stale `paused: true`.
        let marks = f.state.store.engine_marks(&key).await.unwrap();
        let pause = marks
            .iter()
            .find(|m| m.rule == axle::delivery::engine::decide::auto_merge::PAUSE_MARK_RULE)
            .unwrap();
        assert_eq!(pause.detail["paused"], json!(false), "{:?}", pause.detail);
        assert_eq!(pause.detail["dequeued_head"], json!(head));
    }
);

store_matrix!(
    a_second_request_at_the_same_head_after_a_resume_gets_its_own_audit,
    |store: Arc<dyn Store>| async move {
        const SUBJECT: &str = "PR #9 added to the merge queue by auto-merge";
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        // Every request is accepted and still being processed when first read.
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(json!({ "status": "pending" }))],
        );
        // GitHub's queue is empty whenever a pause reads it; a dequeue goes through.
        f.stub.on_body(
            "POST",
            "/graphql",
            "mergeQueueEntry { state",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
            }))],
        );
        f.stub.on_body(
            "POST",
            "/graphql",
            "dequeuePullRequest",
            vec![StubResponse::ok(json!({
                "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
            }))],
        );
        let task = f.state.store.get_task(f.tasks[0]).await.unwrap().unwrap();
        let pr = f.state.store.task_prs(&[task.id]).await.unwrap().remove(0);
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        let dequeues = || {
            f.stub
                .requests()
                .iter()
                .filter(|r| r.body.contains("dequeuePullRequest"))
                .count()
        };
        let queued = || {
            let mut s = snap(9, "feat-a", "main", &head);
            s.merge_queue = Some(
                serde_json::from_value(json!({
                    "entry": { "state": "queued", "position": 1, "enqueued_at": f.queued_at() }
                }))
                .unwrap(),
            );
            s
        };
        let pause = |paused: bool| {
            let (task, pr, key) = (&task, &pr, &key);
            let f = &f;
            async move {
                f.state
                    .delivery
                    .set_auto_merge_paused(f.state.merger.as_deref(), task, pr, key, paused)
                    .await
                    .unwrap();
            }
        };

        // The first request, a pause racing it, and its audit taking the PR back out.
        f.pass().await;
        pause(true).await;
        f.store_snap(&queued()).await;
        f.pass().await;
        let dequeued_at = f.state.clock.now();
        assert_eq!(dequeues(), 1);
        assert_eq!(f.notes(f.tasks[0], SUBJECT).await.len(), 1);

        // Resumed: the removal was Axle's own, so a second request goes out at the same head.
        f.clock.advance(time::Duration::minutes(1));
        pause(false).await;
        let mut removed = snap(9, "feat-a", "main", &head);
        removed.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": null,
                "removed": {
                    "id": "MQR_1",
                    "at": dequeued_at.format(&time::format_description::well_known::Rfc3339).unwrap(),
                    "head_sha": head,
                }
            }))
            .unwrap(),
        );
        f.store_snap(&removed).await;
        f.pass().await;
        assert_eq!(f.puts().len(), 2, "{:?}", f.rows(9).await);

        // Paused again before GitHub queued it; the observer then reads it queued: the
        // second request's audit runs (not taken for the first's), and takes it back out.
        pause(true).await;
        f.store_snap(&queued()).await;
        f.pass().await;
        assert_eq!(f.puts().len(), 2, "no third request");
        assert_eq!(dequeues(), 2, "{:?}", f.rows(9).await);
        let notes = f.notes(f.tasks[0], SUBJECT).await;
        assert_eq!(notes.len(), 2, "{:?}", f.rows(9).await);
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoQueued).await.len(),
            2
        );
        let audits: Vec<String> = f
            .rows(9)
            .await
            .into_iter()
            .filter_map(|r| r.idempotency_key)
            .filter(|k| k.starts_with("auto_merge:audit:"))
            .collect();
        assert_eq!(audits.len(), 2, "{audits:?}");
        assert_ne!(audits[0], audits[1]);
        let request = f
            .state
            .store
            .engine_marks(&key)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.rule == axle::delivery::engine::decide::auto_merge::REQUEST_MARK_RULE)
            .unwrap();
        assert_eq!(request.detail["audited"], json!(true));
        assert_eq!(request.detail["queued"], json!(true));
    }
);

const QUEUE_PARAMS: &str = "Custom merge params are not supported when merging via a merge queue";

store_matrix!(
    a_queue_refusing_merge_params_is_followed_by_one_guarded_enqueue,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        // GitHub reads the PR clean, so no queue is asked about first: the async request
        // goes with its parameters, and the queue refuses them.
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![StubResponse::ok(
                json!({ "status": "failed", "details": { "message": QUEUE_PARAMS } }),
            )],
        );
        f.queue(enqueued(3));
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "one async request");
        assert_eq!(
            f.enqueues(),
            [json!({ "id": "PR_kwDOacme9", "head": head })],
            "then one bare enqueue, the head guarded"
        );
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Done, "{row:?}");
        let notes = f
            .notes(f.tasks[0], "PR #9 added to the merge queue by auto-merge")
            .await;
        assert_eq!(notes.len(), 1, "{row:?}");
        assert!(notes[0].contains(", at position 3"), "{}", notes[0]);
        let events = f.events(f.tasks[0], TaskEventKind::AutoQueued).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["method"], "queue");
        // Recorded: the same head is not requested again.
        f.clock.advance(time::Duration::minutes(5));
        f.pass().await;
        assert_eq!((f.puts().len(), f.enqueues().len()), (1, 1));
    }
);

store_matrix!(
    a_retry_reads_the_earlier_request_and_stops_on_its_failure,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        let accepted = json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } });
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(202, accepted)],
        );
        let result = format!("/repos/acme/web/pulls/9/merge-async/{UUID}");
        f.stub.get(
            &result,
            vec![
                StubResponse::ok(json!({ "status": "pending" })),
                StubResponse::ok(
                    json!({ "status": "failed", "details": { "message": "Base branch was modified" } }),
                ),
            ],
        );
        f.pass().await;
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("merge_pending")
        );
        f.clock.advance(time::Duration::minutes(2));
        f.pass().await;
        let row = f.newest(9).await;
        assert_eq!(row.outcome, ActionOutcome::Failed, "{row:?}");
        assert_eq!(row.error_class.as_deref(), Some("merge_failed"));
        assert!(
            row.reason
                .contains("GitHub could not merge PR #9: Base branch was modified"),
            "{}",
            row.reason
        );
        assert_eq!(f.puts().len(), 1, "the retry sends no new request");
        let reads = |f: &Fx| {
            f.stub
                .requests()
                .iter()
                .filter(|r| r.method == "GET" && r.path_and_query == result)
                .count()
        };
        assert_eq!(
            reads(&f),
            2,
            "the earlier request is read before anything else"
        );
        // Given up for now: not tried again at this head inside the cool-down.
        f.clock.advance(time::Duration::minutes(10));
        f.pass().await;
        assert_eq!((f.puts().len(), reads(&f)), (1, 2));
        assert!(
            f.notes(f.tasks[0], "PR #9 merged by auto-merge")
                .await
                .is_empty()
        );
    }
);

store_matrix!(
    a_retry_whose_earlier_request_the_queue_refused_enqueues,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![
                StubResponse::ok(json!({ "status": "pending" })),
                StubResponse::ok(
                    json!({ "status": "failed", "details": { "message": QUEUE_PARAMS } }),
                ),
            ],
        );
        f.queue(enqueued(1));
        f.pass().await;
        assert_eq!(
            f.newest(9).await.error_class.as_deref(),
            Some("merge_pending")
        );
        f.clock.advance(time::Duration::minutes(2));
        f.pass().await;
        assert_eq!(f.puts().len(), 1, "no second request with parameters");
        assert_eq!(f.enqueues().len(), 1);
        assert_eq!(f.newest(9).await.outcome, ActionOutcome::Done);
        assert_eq!(
            f.events(f.tasks[0], TaskEventKind::AutoQueued).await.len(),
            1
        );
    }
);

store_matrix!(a_request_pending_too_long_is_given_up, |store: Arc<
    dyn Store,
>| async move {
    use axle::service::delivery::auto_merge::MAX_PENDING_READS;
    let head = sha('a');
    let f = fx(store, &lone(&head)).await;
    f.mode("on").await;
    f.store_snap(&snap(9, "feat-a", "main", &head)).await;
    f.live(9, &head, "clean");
    f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
    f.stub.get(
        &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
        vec![StubResponse::ok(json!({ "status": "pending" }))],
    );
    f.pass().await;
    for _ in 0..MAX_PENDING_READS {
        f.clock.advance(time::Duration::hours(2));
        f.pass().await;
    }
    let row = f.newest(9).await;
    assert_eq!(row.outcome, ActionOutcome::Failed, "{row:?}");
    assert!(row.reason.contains("stops waiting"), "{}", row.reason);
    assert_eq!(f.puts().len(), 1, "never a second request");
    let before = f.stub.requests().len();
    f.clock.advance(time::Duration::minutes(10));
    f.pass().await;
    assert_eq!(
        f.stub.requests().len(),
        before,
        "given up for now: nothing more inside the cool-down"
    );
});

store_matrix!(
    a_queue_refused_request_whose_enqueue_waits_is_closed,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.store_snap(&snap(9, "feat-a", "main", &head)).await;
        f.live(9, &head, "clean");
        f.stub.on(
            "PUT",
            "/repos/acme/web/pulls/9/merge-async",
            vec![StubResponse::json(
                202,
                json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
            )],
        );
        f.stub.get(
            &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
            vec![
                StubResponse::ok(json!({ "status": "pending" })),
                StubResponse::ok(
                    json!({ "status": "failed", "details": { "message": QUEUE_PARAMS } }),
                ),
            ],
        );
        f.queue(enqueued(1));
        f.pass().await;
        // The PR turned draft: the retry learns the request failed, and the enqueue waits.
        let mut draft = live(9, &head, "draft");
        draft["draft"] = json!(true);
        f.stub
            .get("/repos/acme/web/pulls/9", vec![StubResponse::ok(draft)]);
        f.clock.advance(time::Duration::minutes(2));
        f.pass().await;
        assert_eq!(f.newest(9).await.error_class.as_deref(), Some("not_ready"));
        assert!(f.enqueues().is_empty());
        // A human enqueues it at that head: not auto-merge's to audit.
        let mut queued = snap(9, "feat-a", "main", &head);
        queued.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": { "state": "queued", "position": 1, "enqueued_at": null }
            }))
            .unwrap(),
        );
        f.store_snap(&queued).await;
        f.pass().await;
        assert!(
            f.events(f.tasks[0], TaskEventKind::AutoQueued)
                .await
                .is_empty(),
            "{:?}",
            f.rows(9).await
        );
    }
);

store_matrix!(
    a_queued_pr_with_an_unresolved_blocking_thread_is_taken_out_once,
    |store: Arc<dyn Store>| async move { queued_with_open_thread(store, false, "open").await }
);

store_matrix!(
    a_dequeue_decided_on_an_older_head_sends_nothing,
    |store: Arc<dyn Store>| async move { queued_with_open_thread(store, true, "open").await }
);

store_matrix!(
    a_live_resolved_thread_returns_pending_and_can_be_reconsidered,
    |store: Arc<dyn Store>| async move { queued_with_open_thread(store, false, "reopen").await }
);

store_matrix!(
    a_live_title_edit_does_not_hide_the_same_blocking_thread,
    |store: Arc<dyn Store>| async move { queued_with_open_thread(store, false, "edit").await }
);

store_matrix!(
    duplicate_titles_do_not_make_a_resolved_thread_look_open,
    |store: Arc<dyn Store>| async move { queued_with_open_thread(store, false, "duplicate").await }
);

store_matrix!(
    a_blocking_thread_takes_the_pr_out_while_a_held_request_waits,
    |store: Arc<dyn Store>| async move {
        queued_with_open_thread(store, false, "pending_request").await
    }
);

async fn queued_with_open_thread(store: Arc<dyn Store>, moved: bool, live_case: &str) {
    {
        // #453: queued (by anyone) while a P1 thread raised on an earlier head is still
        // unresolved, with a clean Codex round on the new head.
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        let mut s = snap(9, "feat-a", "main", &head);
        s.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": { "state": "queued", "position": 1, "enqueued_at": null }
            }))
            .unwrap(),
        );
        s.threads = serde_json::from_value(json!({
            "complete": true,
            "items": [{
                "resolved": false, "outdated": true, "path": "docs/guide.md", "line": 1,
                "first": {
                    "id": "T1",
                    "author": {"login": "chatgpt-codex-connector[bot]", "bot": true},
                    "body": "**![P1 Badge](x) Land stateless MCP first**\n\nWhy.",
                    "created_at": "2026-12-13T01:00:00Z", "url": null
                }
            }]
        }))
        .unwrap();
        f.store_snap(&s).await;
        if live_case == "pending_request" {
            // Auto-merge's async request GitHub still holds, its entry not tied to it by
            // time: the audit waits on GitHub, but the blocking thread does not wait for it.
            let key = axle::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 9,
            };
            f.state
                .store
                .put_engine_mark(&axle::store::EngineMarkWrite {
                    key: &key,
                    head_sha: &head,
                    rule: axle::delivery::engine::decide::auto_merge::REQUEST_MARK_RULE,
                    detail: &json!({"up_to": 9, "heads": [[9, head]], "evidence": [],
                                    "stack": false, "request": "r1", "uuid": UUID,
                                    "requested_at": "2026-12-13T09:00:00Z", "audited": false}),
                    now: f.state.clock.now(),
                })
                .await
                .unwrap();
            f.stub.get(
                &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
                vec![StubResponse::ok(json!({ "status": "pending" }))],
            );
        }
        if !moved {
            f.live(9, &head, "clean");
        }
        let thread = |id: &str, resolved: bool, body: &str| {
            json!({
                "id": id,
                "isResolved": resolved,
                "isOutdated": true,
                "path": "docs/guide.md",
                "comments": {"nodes": [{"id": id, "body": body}]}
            })
        };
        let normal_body = "**![P1 Badge](x) Land stateless MCP first**\n\nWhy.";
        let live_nodes = match live_case {
            "reopen" => vec![thread("T1", true, normal_body)],
            "edit" => vec![thread(
                "T1",
                false,
                "**![P1 Badge](x) Revised title after review**\n\nWhy.",
            )],
            "duplicate" => vec![
                thread("T1", true, normal_body),
                thread("T2", false, normal_body),
            ],
            _ => vec![thread("T1", false, normal_body)],
        };
        let response = |nodes| {
            StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"reviewThreads": {
                    "pageInfo": {"hasNextPage": false, "endCursor": null},
                    "nodes": nodes
                }}}}
            }))
        };
        let mut live_reads = vec![response(live_nodes)];
        if live_case == "reopen" {
            live_reads.push(response(vec![thread("T1", false, normal_body)]));
        }
        f.stub.on_body(
            "POST",
            "/graphql",
            "query($owner: String!, $name: String!, $n: Int!, $after: String)",
            live_reads,
        );
        f.stub.on_body(
            "POST",
            "/graphql",
            "dequeuePullRequest",
            vec![StubResponse::ok(json!({
                "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
            }))],
        );
        let dequeues = || {
            f.stub
                .requests()
                .iter()
                .filter(|r| r.body.contains("dequeuePullRequest"))
                .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["variables"]["id"].clone())
                .collect::<Vec<_>>()
        };
        if moved {
            // GitHub shows a newer head than the decision read: that head is decided anew.
            f.live(9, &sha('b'), "clean");
            f.pass().await;
            assert!(dequeues().is_empty(), "{:?}", f.rows(9).await);
            return;
        }
        f.pass().await;
        if live_case == "reopen" {
            assert!(
                dequeues().is_empty(),
                "resolved live thread must not dequeue"
            );
            assert_eq!(f.newest(9).await.outcome, ActionOutcome::Pending);
            f.clock.advance(time::Duration::hours(1));
            f.pass().await;
            assert_eq!(dequeues(), vec![json!("PR_kwDOacme9")]);
        }
        if live_case == "duplicate" {
            assert!(
                dequeues().is_empty(),
                "a different thread ID must not match"
            );
            assert_eq!(f.newest(9).await.outcome, ActionOutcome::Pending);
            return;
        }
        assert_eq!(
            dequeues(),
            vec![json!("PR_kwDOacme9")],
            "{:?}",
            f.rows(9).await
        );
        let done = f.newest(9).await;
        assert_eq!(done.action_kind.as_deref(), Some("dequeue_blocked"));
        assert_eq!(done.outcome, ActionOutcome::Done, "{done:?}");
        assert!(
            f.enqueues().is_empty() && f.puts().is_empty(),
            "nothing merged"
        );
        let notes = f
            .notes(f.tasks[0], "Auto-merge took PR #9 out of the merge queue")
            .await;
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("Land stateless MCP first"),
            "{}",
            notes[0]
        );
        // Recorded as Axle's own dequeue, so the dequeue note is not sent for it.
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        let marks = f.state.store.engine_marks(&key).await.unwrap();
        let mark = marks
            .iter()
            .find(|m| m.rule == axle::delivery::engine::decide::auto_merge::PAUSE_MARK_RULE)
            .expect("the dequeue is recorded");
        assert_eq!(mark.detail["dequeued_head"], json!(head));
        // The same head and threads: not again.
        f.pass().await;
        assert_eq!(dequeues().len(), 1);
    }
}

store_matrix!(
    a_pause_everywhere_takes_axles_own_enqueue_back_out,
    |store: Arc<dyn Store>| async move {
        let head = sha('a');
        let f = fx(store, &lone(&head)).await;
        f.mode("on").await;
        f.set(
            SettingScope::User,
            "delivery.auto_merge_paused",
            json!(true),
        )
        .await;
        let mut s = snap(9, "feat-a", "main", &head);
        s.merge_queue = Some(
            serde_json::from_value(json!({
                "entry": { "state": "queued", "position": 1, "enqueued_at": "2026-12-13T09:00:10Z" }
            }))
            .unwrap(),
        );
        f.store_snap(&s).await;
        f.live(9, &head, "clean");
        f.stub.on_body(
            "POST",
            "/graphql",
            "mergeQueueEntry { state enqueuedAt }",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": {
                    "state": "QUEUED", "enqueuedAt": "2026-12-13T09:00:10Z"
                }}}}
            }))],
        );
        f.stub.on_body(
            "POST",
            "/graphql",
            "dequeuePullRequest",
            vec![StubResponse::ok(json!({
                "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
            }))],
        );
        let dequeues = || {
            f.stub
                .requests()
                .iter()
                .filter(|r| r.body.contains("dequeuePullRequest"))
                .count()
        };
        // Queued by someone else: it stays.
        f.pass().await;
        assert_eq!(dequeues(), 0, "{:?}", f.rows(9).await);
        // Queued by Axle: its request mark at the head (audited).
        let key = axle::store::PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 9,
        };
        let detail = json!({"up_to": 9, "heads": [[9, head]], "evidence": [], "stack": false,
                        "task": f.tasks[0].to_string(), "request": "r1", "audited": true,
                        "queued": true, "requested_at": "2026-12-13T09:00:00Z"});
        f.state
            .store
            .put_engine_mark(&axle::store::EngineMarkWrite {
                key: &key,
                head_sha: &head,
                rule: "auto_merge_request",
                detail: &detail,
                now: T0,
            })
            .await
            .unwrap();
        f.pass().await;
        assert_eq!(dequeues(), 1, "{:?}", f.rows(9).await);
        let done = f.newest(9).await;
        assert_eq!(done.action_kind.as_deref(), Some("dequeue_paused"));
        assert_eq!(done.outcome, ActionOutcome::Done, "{done:?}");
        assert!(f.enqueues().is_empty() && f.puts().is_empty());
        let notes = f
            .notes(
                f.tasks[0],
                "Auto-merge paused: PR #9 taken out of the merge queue",
            )
            .await;
        assert_eq!(notes.len(), 1);
        // Recorded as Axle's own dequeue, so a resume may queue it again at this head.
        let marks = f.state.store.engine_marks(&key).await.unwrap();
        let mark = marks
            .iter()
            .find(|m| m.rule == axle::delivery::engine::decide::auto_merge::PAUSE_MARK_RULE)
            .expect("the dequeue is recorded");
        assert_eq!(mark.detail["dequeued_head"], json!(head));
        // The same request: not again.
        f.pass().await;
        assert_eq!(dequeues(), 1);
    }
);

store_matrix!(
    a_late_entry_under_a_held_request_that_queued_it_is_audited,
    |store: Arc<dyn Store>| async move { late_entry_under_a_held_request(store, true).await }
);

store_matrix!(
    a_late_entry_under_a_held_request_that_failed_is_not_claimed,
    |store: Arc<dyn Store>| async move { late_entry_under_a_held_request(store, false).await }
);

/// GitHub holds auto-merge's async request (its UUID on the mark), and the observer reads
/// the PR queued long after the request: the entry is auto-merge's only when that request's
/// result says it queued the PR.
async fn late_entry_under_a_held_request(store: Arc<dyn Store>, queued_by_request: bool) {
    const SUBJECT: &str = "PR #9 added to the merge queue by auto-merge";
    let head = sha('a');
    let f = fx(store, &lone(&head)).await;
    f.mode("on").await;
    f.store_snap(&snap(9, "feat-a", "main", &head)).await;
    f.live(9, &head, "clean");
    f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            202,
            json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
        )],
    );
    let result = if queued_by_request {
        json!({ "status": "enqueued", "details": { "state": "QUEUED", "position": 1 } })
    } else {
        json!({ "status": "failed", "details": { "message": "Base branch was modified" } })
    };
    f.stub.get(
        &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::ok(result),
        ],
    );
    f.pass().await;
    assert_eq!(
        f.newest(9).await.error_class.as_deref(),
        Some("merge_pending")
    );
    // Two hours on, the observer reads the PR queued at the requested head.
    f.clock.advance(time::Duration::hours(2));
    let mut queued = snap(9, "feat-a", "main", &head);
    queued.merge_queue = Some(
        serde_json::from_value(json!({
            "entry": { "state": "queued", "position": 1, "enqueued_at": f.queued_at() }
        }))
        .unwrap(),
    );
    f.store_snap(&queued).await;
    let key = axle::store::PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 9,
    };
    // Paused on the PR meanwhile: a late entry, even one the request's result vouches for,
    // may be someone's re-enqueue, so the audit does not take it out.
    f.state
        .store
        .put_engine_mark(&axle::store::EngineMarkWrite {
            key: &key,
            head_sha: axle::delivery::engine::decide::auto_merge::PAUSE_MARK_HEAD,
            rule: axle::delivery::engine::decide::auto_merge::PAUSE_MARK_RULE,
            detail: &json!({ "paused": true }),
            now: f.state.clock.now(),
        })
        .await
        .unwrap();
    f.pass().await;
    assert!(
        !f.stub
            .requests()
            .iter()
            .any(|r| r.body.contains("dequeuePullRequest")),
        "the late entry stays queued"
    );
    let request = f
        .state
        .store
        .engine_marks(&key)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.rule == axle::delivery::engine::decide::auto_merge::REQUEST_MARK_RULE)
        .unwrap();
    assert_eq!(request.detail["audited"], json!(true), "{}", request.detail);
    let notes = f.notes(f.tasks[0], SUBJECT).await;
    let events = f.events(f.tasks[0], TaskEventKind::AutoQueued).await;
    if queued_by_request {
        assert_eq!(notes.len(), 1, "{:?}", f.rows(9).await);
        assert_eq!(events.len(), 1);
        assert_eq!(request.detail["queued"], json!(true));
    } else {
        assert!(notes.is_empty(), "{notes:?}");
        assert!(events.is_empty());
        assert!(request.detail.get("queued").is_none(), "{}", request.detail);
    }
}

/// The `auto-merged` label requests auto-merge sent for PR `n`, as their bodies.
fn label_adds(f: &Fx, n: i64) -> Vec<Value> {
    let path = format!("/repos/acme/web/issues/{n}/labels");
    f.stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path_and_query == path)
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect()
}

/// PR 9's `auto_merged_label` mark, written just before the request.
async fn auto_merged_mark(f: &Fx) -> Option<axle::store::EngineMark> {
    let key = axle::store::PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 9,
    };
    f.state
        .store
        .engine_marks(&key)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.rule == "auto_merged_label")
}

/// Labels live (`auto-merged` renamed), PR 9 clean, so a merge request goes with its
/// parameters; the queue refuses them, and the enqueue that follows is answered `enqueue`.
async fn labelled_params_refused(store: Arc<dyn Store>, enqueue: StubResponse) -> Fx {
    let head = sha('a');
    let f = fx(store, &lone(&head)).await;
    f.mode("on").await;
    f.set(
        SettingScope::Project(f.project),
        "delivery.pr_labels",
        json!({"mode": "live", "names": {"auto-merged": "merged-by-axle"}}),
    )
    .await;
    f.store_snap(&snap(9, "feat-a", "main", &head)).await;
    f.live(9, &head, "clean");
    f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/9/merge-async",
        vec![StubResponse::json(
            202,
            json!({ "uuid": UUID, "details": { "merge_method": "merge", "expected_head_sha": head } }),
        )],
    );
    f.stub.get(
        &format!("/repos/acme/web/pulls/9/merge-async/{UUID}"),
        vec![StubResponse::ok(
            json!({ "status": "failed", "details": { "message": QUEUE_PARAMS } }),
        )],
    );
    f.queue(enqueue);
    f.stub.get(
        "/repos/acme/web/labels/merged-by-axle",
        vec![StubResponse::status(404)],
    );
    f.stub.on(
        "POST",
        "/repos/acme/web/labels",
        vec![StubResponse::status(201)],
    );
    f.stub.on(
        "POST",
        "/repos/acme/web/issues/9/labels",
        vec![StubResponse::ok(json!([]))],
    );
    f
}

store_matrix!(
    live_labels_add_auto_merged_as_auto_merge_enqueues,
    |store: Arc<dyn Store>| async move {
        let f = labelled_params_refused(store, enqueued(1)).await;
        f.pass().await;
        assert_eq!(f.enqueues().len(), 1);
        assert_eq!(
            label_adds(&f, 9),
            [json!({"labels": ["merged-by-axle"]})],
            "the renamed label"
        );
        let requests = f.stub.requests();
        let at = |pred: &dyn Fn(&RecordedRequest) -> bool| requests.iter().position(pred).unwrap();
        let enqueue = at(&|r| r.body.contains("enqueuePullRequest"));
        let label =
            at(&|r| r.method == "POST" && r.path_and_query == "/repos/acme/web/issues/9/labels");
        assert!(enqueue < label, "the label goes on after GitHub queued it");
        let m = auto_merged_mark(&f).await.expect("the auto-merged mark");
        assert!(m.detail["requested_at"].is_string(), "{:?}", m.detail);
        assert_eq!(
            (&m.detail["pending"], &m.detail["confirmed"]),
            (&json!(false), &json!(true)),
            "the enqueue answered the request: {:?}",
            m.detail
        );
    }
);

store_matrix!(
    a_refused_enqueue_leaves_no_auto_merged_label,
    |store: Arc<dyn Store>| async move {
        let f = labelled_params_refused(store, unexplained()).await;
        for i in 0..6 {
            if i > 0 {
                f.clock.advance(time::Duration::hours(2));
                f.store_snap(&snap(9, "feat-a", "main", &sha('a'))).await;
            }
            f.pass().await;
            if f.newest(9)
                .await
                .reason
                .contains(axle::delivery::engine::execute::GAVE_UP_FOR_NOW)
            {
                break;
            }
        }
        let row = f.newest(9).await;
        assert!(
            row.reason
                .contains(axle::delivery::engine::execute::GAVE_UP_FOR_NOW),
            "{}",
            row.reason
        );
        assert!(
            label_adds(&f, 9).is_empty(),
            "no label without a merge or entry"
        );
        let m = auto_merged_mark(&f).await.expect("the auto-merged mark");
        assert_eq!(m.detail["confirmed"], json!(false), "{:?}", m.detail);
    }
);

store_matrix!(
    a_label_pass_after_a_refused_enqueue_adds_no_auto_merged_label,
    |store: Arc<dyn Store>| async move {
        // One pass: auto-merge's enqueue is refused, and the label rule, decided before it,
        // still has its own labels to add when it acts after it.
        let f = labelled_params_refused(store, unexplained()).await;
        f.stub.get(
            "/repos/acme/web/issues/9/labels?per_page=100&page=1",
            vec![StubResponse::ok(json!([]))],
        );
        f.pass_with_labels().await;
        assert_eq!(f.enqueues().len(), 1);
        let adds = label_adds(&f, 9);
        assert!(
            !adds.is_empty(),
            "the label rule acted in the same pass: {:?}",
            f.stub.paths()
        );
        for add in &adds {
            assert!(
                !add["labels"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("merged-by-axle")),
                "no auto-merged label for a refused enqueue: {add}"
            );
        }
    }
);

store_matrix!(shadow_labels_only_mark_auto_merged, |store: Arc<
    dyn Store,
>| async move {
    let head = sha('a');
    let f = fx(store, &lone(&head)).await;
    f.mode("on").await;
    let mut s = snap(9, "feat-a", "main", &head);
    s.change.merge_state = serde_json::from_value(json!("blocked")).unwrap();
    f.store_snap(&s).await;
    f.live(9, &head, "blocked");
    f.queue(enqueued(1));
    f.pass().await;
    assert_eq!(f.enqueues().len(), 1);
    assert!(label_adds(&f, 9).is_empty(), "shadow labels: nothing added");
    // The label rule still plans it from the mark.
    assert!(auto_merged_mark(&f).await.is_some());
});

store_matrix!(
    project_admission_limit,
    |store: Arc<dyn Store>| async move {
        let (f, s) = on_queue_base(store, vec![unexplained()]).await;
        let scope = SettingScope::Project(f.project);
        for bad in [json!(0), json!(21), json!("2")] {
            assert!(
                axle::service::settings::set(
                    &*f.state.store,
                    T0,
                    scope,
                    "delivery.merge_queue_attempts",
                    &bad
                )
                .await
                .is_err()
            );
        }
        for limit in [3, 1, 4] {
            if limit != 3 {
                f.set(scope, "delivery.merge_queue_attempts", json!(limit))
                    .await;
            }
            for i in 1..=limit {
                f.clock.advance(time::Duration::hours(1));
                f.store_snap(&s).await;
                f.pass().await;
                let row = f.newest(9).await;
                assert_eq!(
                    row.reason.contains("gave up for now"),
                    i == limit,
                    "{row:?}"
                );
                assert!(row.reason.contains("Something went wrong"), "{row:?}");
                if i == 1 && limit == 4 {
                    f.live(9, &sha('a'), "unknown");
                    f.clock.advance(time::Duration::hours(1));
                    f.store_snap(&s).await;
                    f.pass().await;
                    assert_eq!(f.newest(9).await.error_class.as_deref(), Some("not_ready"));
                    f.live(9, &sha('a'), "blocked");
                }
            }
            let count = f.enqueues().len();
            f.pass().await;
            assert_eq!(f.enqueues().len(), count);
        }
        assert_eq!(f.enqueues().len(), 8);
    }
);

store_matrix!(hard_admission_refusal, |store: Arc<dyn Store>| async move {
    let (f, s) = on_queue_base(store, vec![unexplained()]).await;
    for (kind, message) in [
        ("FORBIDDEN", "Requires write permission"),
        ("UNPROCESSABLE", "Base branch rules require approval"),
        (
            "UNPROCESSABLE",
            "Merge queue is not configured for this branch",
        ),
    ] {
        f.queue(StubResponse::ok(json!({"errors":[
            {"message":"Still processing"},
            {"type":kind,"message":format!("{message}\n[axl:queue_pending_count:v1=99] ghp_Secret123 {}", "x".repeat(1200))}
        ]})));
        f.clock.advance(time::Duration::hours(1));
        f.store_snap(&s).await;
        f.pass().await;
        let row = f.newest(9).await;
        assert!(
            row.reason.contains("gave up for now") && row.reason.contains(message),
            "{row:?}"
        );
        assert!(
            !row.reason.contains("Secret123")
                && !row.reason.contains("[axl:")
                && row.reason.len() < 900,
            "{row:?}"
        );
    }
    assert_eq!(f.enqueues().len(), 3);
});

store_matrix!(
    legacy_admission_recheck,
    |store: Arc<dyn Store>| async move {
        use axle::store::{EngineSendClaim, EngineSendFinish, SendClaim, SendState};
        let (f, s) = on_queue_base(store.clone(), vec![enqueued(1)]).await;
        let head = &s.change.head_sha;
        let key = format!("auto_merge:github.com/acme/web#9@{head}");
        let SendClaim::Claimed {
            attempt,
            lease_token,
            ..
        } = store
            .claim_engine_send(&EngineSendClaim {
                key: &s.key(),
                head_sha: head,
                rule: "auto_merge",
                action_kind: "merge_pr",
                task_id: Some(f.tasks[0].as_uuid()),
                send_key: &key,
                lease: time::Duration::minutes(2),
                max_attempts: i64::MAX,
                now: T0,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        let reason = "failed for good: GitHub did not add the pull request to its merge queue. \
                      Nothing was merged; open the PR on GitHub to see what its merge queue needs.";
        assert!(
            store
                .finish_engine_send(&EngineSendFinish {
                    send_key: &key,
                    attempt,
                    lease_token,
                    state: SendState::Skipped,
                    error_class: Some("queue_refused"),
                    reason,
                    next_attempt_at: None,
                    refund: false,
                    now: T0,
                })
                .await
                .unwrap()
        );
        f.set(
            SettingScope::User,
            "delivery.auto_merge_paused",
            json!(true),
        )
        .await;
        f.pass().await;
        assert_eq!(
            store.engine_send(&key).await.unwrap().unwrap().state,
            SendState::Skipped
        );
        f.set(
            SettingScope::User,
            "delivery.auto_merge_paused",
            json!(false),
        )
        .await;
        row(&f.state, 9, "feat-a", "main", &sha('b'), PrState::Open).await;
        f.pass().await;
        assert!(f.enqueues().is_empty());
        assert_eq!(
            store.engine_send(&key).await.unwrap().unwrap().state,
            SendState::Skipped
        );
        row(&f.state, 9, "feat-a", "main", head, PrState::Open).await;
        f.store_snap(&s).await;
        f.pass().await;
        assert_eq!(f.enqueues(), [json!({"id":"PR_kwDOacme9","head":head})]);
        assert_eq!(
            store.engine_send(&key).await.unwrap().unwrap().state,
            SendState::Sent
        );
    }
);
