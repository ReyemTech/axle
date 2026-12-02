//! **Merge PR** from the task page (`DeliveryService::merge_from_ui`) against the scripted
//! GitHub stub: readiness is checked again before the merge, the head is guarded with `sha`,
//! the repository's merge method is used, and every refusal merges nothing.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::github::client::{MergeMethod, MergeRefused};
use axle::domain::{
    CiState, DeliveryStage, MessageKind, PrState, Project, SessionId, Severity, Task, TaskEventKind,
};
use axle::http::AppState;
use axle::service::delivery::merge::{MergeError, MergeOutcome};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask};
use axle::settings::SettingScope;
use axle::store::{CiWrite, NewFinding, PrSnapshot, ReviewWrite, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const KEY: &str = "github.com/acme/web";
const PULL: &str = "/repos/acme/web/pulls/12";
const REPO: &str = "/repos/acme/web";
const MERGE: &str = "/repos/acme/web/pulls/12/merge";
const GRAPHQL: &str = "/graphql";

struct Fx {
    stub: GithubStub,
    store: Arc<dyn Store>,
    _db: common::TempDb,
    state: AppState,
    owner: Resolved,
    project: Project,
}

async fn fx_with(merge_token: Option<&str>) -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let merge_token = merge_token.map(str::to_string);
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("r0k".into()),
        "AXL_GITHUB_MERGE_TOKEN" => merge_token.clone(),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some(KEY.into()),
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
    Fx {
        stub,
        store,
        _db: db,
        state,
        owner,
        project,
    }
}

async fn fx() -> Fx {
    fx_with(Some("w0k")).await
}

impl Fx {
    /// A claimed task linked to PR #12, read by GitHub as `mergeable` with CI `ci`.
    async fn linked(&self, mergeable: &str, ci: CiState) -> Task {
        let t = self
            .state
            .tasks
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    title: "ship it".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, t.id).await.unwrap();
        self.state
            .delivery
            .link_pr(
                Caller::Agent(&self.owner),
                t.id,
                "https://github.com/acme/web/pull/12",
            )
            .await
            .unwrap();
        let now = self.state.clock.now();
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web".into(),
                    number: 12,
                    state: PrState::Open,
                    title: "Change".into(),
                    head_ref: "feat/x".into(),
                    head_sha: "aa1".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: Some(mergeable.into()),
                },
                now,
            )
            .await
            .unwrap();
        self.store
            .set_ci(&CiWrite {
                task: t.id,
                repo: "acme/web".into(),
                number: 12,
                head_sha: "aa1".into(),
                state: ci,
                failing: vec![],
                note: None,
                now,
            })
            .await
            .unwrap();
        t
    }

    async fn allow(&self, on: bool) {
        axle::service::settings::set(
            &*self.store,
            self.state.clock.now(),
            SettingScope::Project(self.project.id),
            "delivery.allow_ui_merge",
            &json!(on),
        )
        .await
        .unwrap();
    }

    /// GitHub's live PR, its repository's merge methods, and the merge answer.
    fn github(&self, head: &str, state: &str, merge: StubResponse) {
        self.stub
            .get(PULL, vec![StubResponse::ok(live(head, state))]);
        self.stub.get(
            REPO,
            vec![StubResponse::ok(json!({
                "allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": false
            }))],
        );
        self.stub.on("PUT", MERGE, vec![merge]);
    }

    async fn merge(&self, t: &Task) -> Result<axle::service::delivery::merge::Merged, MergeError> {
        self.submit(t).await.map(|o| match o {
            MergeOutcome::Merged(m) => m,
            MergeOutcome::Queued(q) => panic!("queued, not merged: {q:?}"),
        })
    }

    /// **Merge PR**, whatever it did.
    async fn submit(&self, t: &Task) -> Result<MergeOutcome, MergeError> {
        self.state
            .delivery
            .merge_from_ui(t.id, self.state.merger.as_deref())
            .await
    }

    /// Whether `main` has a merge queue, as GitHub answers the read token.
    fn queue(&self, has: bool) {
        let queue = if has {
            json!({ "id": "MQ_main" })
        } else {
            Value::Null
        };
        self.stub.on_as(
            "POST",
            GRAPHQL,
            "Bearer r0k",
            vec![StubResponse::ok(
                json!({ "data": { "repository": { "mergeQueue": queue } } }),
            )],
        );
    }

    /// GitHub's answers to `enqueuePullRequest` (sent with the merge token).
    fn enqueue(&self, answers: Vec<StubResponse>) {
        self.stub.on_as("POST", GRAPHQL, "Bearer w0k", answers);
    }

    fn posts(&self) -> Vec<common::github_stub::RecordedRequest> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .collect()
    }

    fn puts(&self) -> Vec<common::github_stub::RecordedRequest> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "PUT")
            .collect()
    }
}

fn live(head: &str, mergeable_state: &str) -> Value {
    json!({
        "number": 12, "state": "open", "title": "Change",
        "html_url": "https://github.com/acme/web/pull/12",
        "merged_at": null, "merge_commit_sha": null,
        "head": { "ref": "feat/x", "sha": head },
        "base": { "ref": "main", "repo": { "default_branch": "main" } },
        "mergeable": mergeable_state == "clean", "mergeable_state": mergeable_state,
        "draft": mergeable_state == "draft",
        "node_id": "PR_kwDOacme12",
    })
}

fn merged() -> StubResponse {
    StubResponse::ok(
        json!({ "merged": true, "sha": "abc123", "message": "Pull Request successfully merged" }),
    )
}

#[tokio::test]
async fn a_ready_pr_merges_with_its_head_guarded() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    let m = f.merge(&t).await.unwrap();
    assert_eq!((m.number, m.method), (12, MergeMethod::Merge));
    assert_eq!(m.sha.as_deref(), Some("abc123"));

    let puts = f.puts();
    assert_eq!(puts.len(), 1);
    let body: Value = serde_json::from_str(&puts[0].body).unwrap();
    assert_eq!(body, json!({ "sha": "aa1", "merge_method": "merge" }));
    assert_eq!(
        puts[0].authorization.as_deref(),
        Some("Bearer w0k"),
        "the merge token, not the read token"
    );
    let reads: Vec<_> = f
        .stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET")
        .collect();
    // The PR is read with the read token; the merge settings with the merge token.
    for r in &reads {
        let want = if r.path_and_query == REPO {
            "Bearer w0k"
        } else {
            "Bearer r0k"
        };
        assert_eq!(
            r.authorization.as_deref(),
            Some(want),
            "{}",
            r.path_and_query
        );
    }
    assert!(
        reads.iter().any(|r| r.path_and_query == PULL),
        "GitHub's view is read again first"
    );
    assert!(f.posts().is_empty(), "a clean PR never asks about a queue");

    let events = f.store.task_events(t.id).await.unwrap();
    let e = events
        .iter()
        .find(|e| e.kind == TaskEventKind::MergedFromUi)
        .expect("history records the merge");
    assert_eq!(e.payload.as_ref().unwrap()["head_sha"], "aa1");
    assert_eq!(e.payload.as_ref().unwrap()["method"], "merge");
    let notes: Vec<_> = f
        .store
        .task_thread(t.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.kind == MessageKind::System)
        .collect();
    assert_eq!(
        notes.last().and_then(|m| m.subject.as_deref()),
        Some("PR #12 merged from the task page")
    );
}

#[tokio::test]
async fn a_moved_head_merges_nothing() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    // GitHub's head is a commit whose CI Axle never read.
    f.github("bb2", "clean", merged());
    assert!(matches!(f.merge(&t).await, Err(MergeError::Stale)));
    assert!(f.puts().is_empty(), "nothing is sent");

    // The head moves between the read and the merge: GitHub's 409 is passed on.
    f.github(
        "aa1",
        "clean",
        StubResponse::json(409, json!({ "message": "Head branch was modified" })),
    );
    let err = f.merge(&t).await.unwrap_err();
    assert!(
        matches!(err, MergeError::Refused(MergeRefused::HeadMoved)),
        "{err}"
    );
    assert!(err.to_string().contains("wait for the poller"), "{err}");
    assert!(
        !f.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == TaskEventKind::MergedFromUi)
    );
}

#[tokio::test]
async fn an_unmergeable_pr_merges_nothing() {
    let f = fx().await;
    // Axle's own reading says no: no request goes to GitHub at all.
    let t = f.linked("dirty", CiState::Failing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    match f.merge(&t).await {
        Err(MergeError::NotReady(why)) => {
            assert_eq!(why, ["CI is failing.", "The PR has merge conflicts."]);
        }
        other => panic!("{other:?}"),
    }
    assert!(f.stub.requests().is_empty());

    // Ready by Axle's last poll, but GitHub now says branch rules block it.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "blocked", merged());
    let err = f.merge(&t).await.unwrap_err();
    assert!(matches!(err, MergeError::GithubNotReady(_)), "{err}");
    assert!(f.puts().is_empty());

    // GitHub refuses the merge itself (405).
    f.github(
        "aa1",
        "clean",
        StubResponse::json(405, json!({ "message": "Pull Request is not mergeable" })),
    );
    let err = f.merge(&t).await.unwrap_err();
    assert!(
        matches!(err, MergeError::Refused(MergeRefused::NotMergeable)),
        "{err}"
    );
    assert!(err.to_string().contains("(405)"), "{err}");
    assert!(
        !err.to_string().contains("Pull Request is not mergeable"),
        "GitHub's own words are not passed on"
    );
}

#[tokio::test]
async fn blocking_findings_the_setting_and_the_token_are_checked_again() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.github("aa1", "clean", merged());
    // Off by default.
    assert!(matches!(f.merge(&t).await, Err(MergeError::Off)));
    f.allow(true).await;
    assert!(
        f.store
            .record_review(&ReviewWrite {
                task: t.id,
                number: 12,
                review_state: axle::domain::ReviewState::Commented,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: None,
                repo: "acme/web".into(),
                findings: vec![NewFinding {
                    comment_id: 5,
                    severity: Severity::P1,
                    author: "codex".into(),
                    title: "Guard it".into(),
                    path: None,
                    line: Some(3),
                    url: None,
                }],
                settled: vec![],
                note: None,
                now: T0,
            })
            .await
            .unwrap()
    );
    match f.merge(&t).await {
        Err(MergeError::NotReady(why)) => {
            assert_eq!(why, ["1 open review finding at P2 or above."]);
        }
        other => panic!("{other:?}"),
    }
    assert!(f.puts().is_empty());

    // Without a merge token nothing can merge, whatever the setting says.
    let f = fx_with(None).await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    assert!(f.state.merger.is_none());
    assert!(matches!(f.merge(&t).await, Err(MergeError::NoCredential)));
}

#[tokio::test]
async fn the_first_allowed_method_is_used() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub.get(
        REPO,
        vec![StubResponse::ok(json!({
            "allow_merge_commit": false, "allow_squash_merge": true, "allow_rebase_merge": true
        }))],
    );
    assert_eq!(f.merge(&t).await.unwrap().method, MergeMethod::Squash);
    let body: Value = serde_json::from_str(&f.puts()[0].body).unwrap();
    assert_eq!(body["merge_method"], "squash");
}

/// The `merge_method` of each merge sent, in order.
fn methods_sent(f: &Fx) -> Vec<String> {
    f.puts()
        .iter()
        .map(|p| {
            serde_json::from_str::<Value>(&p.body).unwrap()["merge_method"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

fn not_allowed(what: &str) -> StubResponse {
    StubResponse::json(
        405,
        json!({ "message": format!("{what} are not allowed on this repository.") }),
    )
}

#[tokio::test]
async fn merge_settings_are_read_with_the_merge_token() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    // The read token is shown no merge settings; the merge token sees squash only.
    f.stub
        .get(REPO, vec![StubResponse::ok(json!({ "name": "web" }))]);
    f.stub.on_as(
        "GET",
        REPO,
        "Bearer w0k",
        vec![StubResponse::ok(json!({
            "allow_merge_commit": false, "allow_squash_merge": true, "allow_rebase_merge": false
        }))],
    );
    assert_eq!(f.merge(&t).await.unwrap().method, MergeMethod::Squash);
    assert_eq!(methods_sent(&f), ["squash"], "no blind first guess");
    let repo_reads: Vec<_> = f
        .stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.path_and_query == REPO)
        .collect();
    assert_eq!(repo_reads.len(), 1);
    assert_eq!(repo_reads[0].authorization.as_deref(), Some("Bearer w0k"));
}

#[tokio::test]
async fn unknown_merge_settings_try_the_methods_in_order() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub
        .get(REPO, vec![StubResponse::ok(json!({ "name": "web" }))]);
    f.stub
        .on("PUT", MERGE, vec![not_allowed("Merge commits"), merged()]);
    let m = f.merge(&t).await.unwrap();
    assert_eq!(m.method, MergeMethod::Squash);
    assert_eq!(methods_sent(&f), ["merge", "squash"]);
    let events = f.store.task_events(t.id).await.unwrap();
    let e = events
        .iter()
        .find(|e| e.kind == TaskEventKind::MergedFromUi)
        .unwrap();
    assert_eq!(e.payload.as_ref().unwrap()["method"], "squash");

    // A 405 that is not about the method stops at once.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github(
        "aa1",
        "clean",
        StubResponse::json(405, json!({ "message": "Pull Request is not mergeable" })),
    );
    f.stub.get(REPO, vec![StubResponse::ok(json!({}))]);
    assert!(matches!(
        f.merge(&t).await,
        Err(MergeError::Refused(MergeRefused::NotMergeable))
    ));
    assert_eq!(methods_sent(&f), ["merge"]);
}

#[tokio::test]
async fn every_method_refused_says_so() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub.get(REPO, vec![StubResponse::ok(json!({}))]);
    f.stub.on(
        "PUT",
        MERGE,
        vec![
            not_allowed("Merge commits"),
            not_allowed("Squash merges"),
            not_allowed("Rebase merges"),
            merged(),
        ],
    );
    let err = f.merge(&t).await.unwrap_err();
    assert!(matches!(err, MergeError::AllMethodsRefused(_)), "{err}");
    assert!(
        err.to_string().contains("(merge, squash, rebase)")
            && err.to_string().contains("nothing was merged"),
        "{err}"
    );
    assert_eq!(
        methods_sent(&f),
        ["merge", "squash", "rebase"],
        "at most the three"
    );
    assert!(
        !f.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == TaskEventKind::MergedFromUi)
    );
}

/// GitHub's undocumented wording for a merge into a queue-protected branch; Axle matches
/// only "merge queue" in it.
fn queue_required() -> StubResponse {
    StubResponse::json(
        405,
        json!({ "message": "Repository rule violations found\n\nChanges must be made through the merge queue" }),
    )
}

fn entry(position: i64) -> StubResponse {
    StubResponse::ok(
        json!({ "data": { "enqueuePullRequest": { "mergeQueueEntry": {
        "id": "MQE_1", "position": position, "state": "QUEUED"
    } } } }),
    )
}

#[tokio::test]
async fn a_queue_required_refusal_enqueues_the_same_head() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", queue_required());
    f.enqueue(vec![entry(2)]);
    let q = match f.submit(&t).await.unwrap() {
        MergeOutcome::Queued(q) => q,
        other => panic!("{other:?}"),
    };
    assert_eq!((q.number, q.position), (12, Some(2)));
    assert_eq!(q.state.as_deref(), Some("QUEUED"));
    assert_eq!(methods_sent(&f), ["merge"], "one REST try, then the queue");

    let posts = f.posts();
    assert_eq!(posts.len(), 1, "the 405 named the queue: no lookup needed");
    assert_eq!(posts[0].authorization.as_deref(), Some("Bearer w0k"));
    let body: Value = serde_json::from_str(&posts[0].body).unwrap();
    assert!(
        body["query"]
            .as_str()
            .unwrap()
            .contains("enqueuePullRequest")
    );
    assert_eq!(
        body["variables"],
        json!({ "id": "PR_kwDOacme12", "head": "aa1" })
    );

    let events = f.store.task_events(t.id).await.unwrap();
    assert!(!events.iter().any(|e| e.kind == TaskEventKind::MergedFromUi));
    let e = events
        .iter()
        .find(|e| e.kind == TaskEventKind::QueuedFromUi)
        .expect("history records the enqueue");
    assert_eq!(e.payload.as_ref().unwrap()["head_sha"], "aa1");
    assert_eq!(e.payload.as_ref().unwrap()["position"], 2);
    let notes: Vec<_> = f
        .store
        .task_thread(t.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.kind == MessageKind::System)
        .collect();
    assert_eq!(
        notes.last().and_then(|m| m.subject.as_deref()),
        Some("PR #12 added to the merge queue from the task page")
    );
}

#[tokio::test]
async fn any_405_on_a_branch_with_a_queue_enqueues() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    // Worded differently from what Axle matches: the branch's queue decides.
    f.github(
        "aa1",
        "clean",
        StubResponse::json(405, json!({ "message": "Pull Request is not mergeable" })),
    );
    f.queue(true);
    f.enqueue(vec![entry(1)]);
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Queued(_)
    ));
}

#[tokio::test]
async fn an_enqueue_with_a_moved_head_merges_nothing() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", queue_required());
    // GitHub refuses without saying why; read again, the head has moved.
    f.stub.get(
        PULL,
        vec![
            StubResponse::ok(live("aa1", "clean")),
            StubResponse::ok(live("bb2", "clean")),
        ],
    );
    f.enqueue(vec![StubResponse::ok(json!({
        "data": { "enqueuePullRequest": null },
        "errors": [{ "type": "UNPROCESSABLE", "message": "Something went wrong" }]
    }))]);
    let err = f.submit(&t).await.unwrap_err();
    assert!(
        matches!(err, MergeError::Refused(MergeRefused::HeadMoved)),
        "{err}"
    );
    assert!(!err.to_string().contains("Something went wrong"), "{err}");
    assert!(
        !f.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == TaskEventKind::QueuedFromUi)
    );

    // GitHub says the expected head did not match: a moved head without a second read.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", queue_required());
    f.enqueue(vec![StubResponse::ok(json!({
        "data": { "enqueuePullRequest": null },
        "errors": [{ "message": "Expected head oid aa1 does not match the pull request head" }]
    }))]);
    assert!(matches!(
        f.submit(&t).await,
        Err(MergeError::Refused(MergeRefused::HeadMoved))
    ));

    // Refused with the head unchanged: the queue's own refusal.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", queue_required());
    f.enqueue(vec![StubResponse::ok(json!({
        "errors": [{ "type": "UNPROCESSABLE", "message": "Pull request is not ready" }]
    }))]);
    let err = f.submit(&t).await.unwrap_err();
    assert!(
        matches!(err, MergeError::Refused(MergeRefused::QueueRefused)),
        "{err}"
    );
    assert!(err.to_string().contains("merge queue"), "{err}");
}

#[tokio::test]
async fn blocked_is_ready_only_when_the_branch_has_a_queue() {
    // With a queue: offered as ready, and pressing goes straight to the queue.
    let f = fx().await;
    let t = f.linked("blocked", CiState::Passing).await;
    f.allow(true).await;
    f.queue(true);
    let offer = f
        .state
        .delivery
        .merge_offer(&t, f.state.merger.as_deref())
        .await
        .unwrap()
        .unwrap();
    assert!(offer.not_ready.is_empty(), "{:?}", offer.not_ready);
    assert!(offer.queue);
    f.github("aa1", "blocked", merged());
    f.enqueue(vec![entry(1)]);
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Queued(_)
    ));
    assert!(f.puts().is_empty(), "no direct merge is tried");
    let lookups = f
        .posts()
        .into_iter()
        .filter(|r| r.authorization.as_deref() == Some("Bearer r0k"))
        .count();
    assert_eq!(lookups, 1, "the queue lookup is kept for the cycle");

    // With CI failing, blocked stays blocked even behind a queue.
    let f = fx().await;
    let t = f.linked("blocked", CiState::Failing).await;
    f.allow(true).await;
    f.queue(true);
    let offer = f
        .state
        .delivery
        .merge_offer(&t, f.state.merger.as_deref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        offer.not_ready,
        ["CI is failing.", "Branch rules block the merge."]
    );

    // Without a queue: not ready, and nothing is sent.
    let f = fx().await;
    let t = f.linked("blocked", CiState::Passing).await;
    f.allow(true).await;
    f.queue(false);
    let offer = f
        .state
        .delivery
        .merge_offer(&t, f.state.merger.as_deref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(offer.not_ready, ["Branch rules block the merge."]);
    assert!(!offer.queue);
    match f.submit(&t).await {
        Err(MergeError::NotReady(why)) => assert_eq!(why, ["Branch rules block the merge."]),
        other => panic!("{other:?}"),
    }
    assert!(f.puts().is_empty());
}

/// GitHub's PR #12 merged, as a read after the merge returns it.
fn live_merged() -> Value {
    let mut v = live("aa1", "unknown");
    v["state"] = json!("closed");
    v["merged_at"] = json!("2026-11-28T10:05:00Z");
    v["merge_commit_sha"] = json!("abc123");
    v
}

#[tokio::test]
async fn a_merge_from_the_ui_records_the_merged_pr_without_the_poller() {
    // The poller may follow only a stack's current (top) PR, so the bottom PR merged here
    // must not stay `open` in the store, or every later attempt selects it again.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub.get(
        PULL,
        vec![
            StubResponse::ok(live("aa1", "clean")),
            StubResponse::ok(live_merged()),
        ],
    );
    f.merge(&t).await.unwrap();
    let pr = f.store.task_pr(t.id).await.unwrap().unwrap();
    assert_eq!(pr.state, PrState::Merged, "the merge is recorded at once");
    assert_eq!(pr.merge_commit_sha.as_deref(), Some("abc123"));

    // A PR merged elsewhere and not yet read: the refusal records GitHub's state too.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub.get(PULL, vec![StubResponse::ok(live_merged())]);
    let err = f.merge(&t).await.unwrap_err();
    assert!(matches!(err, MergeError::GithubNotReady(_)), "{err}");
    assert!(f.puts().is_empty(), "nothing is sent");
    let pr = f.store.task_pr(t.id).await.unwrap().unwrap();
    assert_eq!(pr.state, PrState::Merged);
    let again = f.merge(&t).await.unwrap_err();
    assert!(
        matches!(again, MergeError::NoPr | MergeError::Finished),
        "the merged PR is not selected again: {again}"
    );
}

/// A stack of PRs: **Merge PR** merges the bottom open PR (the first in stack order that is
/// not merged), and a finding on a PR above it does not hold it.
#[tokio::test]
async fn merge_picks_the_bottom_open_pr_of_the_stack() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let now = f.state.clock.now();
    // #11 merged below #12; #13 stacked on #12 (its base is #12's head branch).
    for (n, state, head, base) in [
        (11, PrState::Merged, "feat/w", "main"),
        (13, PrState::Open, "feat/y", "feat/x"),
    ] {
        f.state
            .delivery
            .link_pr(
                Caller::Agent(&f.owner),
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        f.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web".into(),
                    number: n,
                    state,
                    title: format!("Change {n}"),
                    head_ref: head.into(),
                    head_sha: format!("cc{n}"),
                    base_ref: base.into(),
                    default_branch: Some("main".into()),
                    merged_at: (state == PrState::Merged).then_some(T0),
                    merge_commit_sha: (state == PrState::Merged).then(|| "m11".to_string()),
                    mergeable: Some("clean".into()),
                },
                now,
            )
            .await
            .unwrap();
    }
    // A blocking finding on #13 says nothing of #12.
    assert!(
        f.store
            .record_review(&ReviewWrite {
                task: t.id,
                number: 13,
                review_state: axle::domain::ReviewState::Commented,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: None,
                repo: "acme/web".into(),
                findings: vec![NewFinding {
                    comment_id: 9,
                    severity: Severity::P1,
                    author: "codex".into(),
                    title: "Guard it".into(),
                    path: None,
                    line: Some(3),
                    url: None,
                }],
                settled: vec![],
                note: None,
                now: T0,
            })
            .await
            .unwrap()
    );
    let order: Vec<Option<i64>> = f
        .store
        .task_prs(&[t.id])
        .await
        .unwrap()
        .iter()
        .map(|p| p.number)
        .collect();
    assert_eq!(order, [Some(11), Some(12), Some(13)]);
    f.github("aa1", "clean", merged());
    let m = f.merge(&t).await.unwrap();
    assert_eq!(m.number, 12, "the bottom open PR merges first");
    let puts = f.puts();
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].path_and_query, MERGE);
}

#[tokio::test]
async fn merging_a_stacks_bottom_pr_leaves_the_task_open_for_the_next() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    // PR #13 is stacked on #12 (its base is #12's head branch), clean and green too.
    f.state
        .delivery
        .link_pr(
            Caller::Agent(&f.owner),
            t.id,
            "https://github.com/acme/web/pull/13",
        )
        .await
        .unwrap();
    let now = f.state.clock.now();
    f.store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/web".into(),
                number: 13,
                state: PrState::Open,
                title: "Change 13".into(),
                head_ref: "feat/y".into(),
                head_sha: "bb1".into(),
                base_ref: "feat/x".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
            },
            now,
        )
        .await
        .unwrap();
    f.store
        .set_ci(&CiWrite {
            task: t.id,
            repo: "acme/web".into(),
            number: 13,
            head_sha: "bb1".into(),
            state: CiState::Passing,
            failing: vec![],
            note: None,
            now,
        })
        .await
        .unwrap();

    // The bottom PR merges from the task page: recorded, but the task does not move.
    f.github("aa1", "clean", merged());
    f.stub.get(
        PULL,
        vec![
            StubResponse::ok(live("aa1", "clean")),
            StubResponse::ok(live_merged()),
        ],
    );
    assert_eq!(f.merge(&t).await.unwrap().number, 12);
    let task = f.store.get_task(t.id).await.unwrap().unwrap();
    assert!(
        !matches!(task.status, axle::domain::TaskStatus::Done),
        "{:?}",
        task.status
    );
    assert_ne!(task.delivery_stage, Some(DeliveryStage::Merged));

    // The next merge takes #13, and its merge moves the task.
    let top = |state: &str, merged_at: Value| {
        let mut v = live("bb1", "clean");
        v["number"] = json!(13);
        v["html_url"] = json!("https://github.com/acme/web/pull/13");
        v["head"] = json!({ "ref": "feat/y", "sha": "bb1" });
        v["state"] = json!(state);
        v["merged_at"] = merged_at.clone();
        if !merged_at.is_null() {
            v["merge_commit_sha"] = json!("def456");
        }
        v
    };
    f.stub.get(
        "/repos/acme/web/pulls/13",
        vec![
            StubResponse::ok(top("open", Value::Null)),
            StubResponse::ok(top("closed", json!("2026-11-28T10:10:00Z"))),
        ],
    );
    f.stub
        .on("PUT", "/repos/acme/web/pulls/13/merge", vec![merged()]);
    assert_eq!(f.merge(&t).await.unwrap().number, 13);
    let task = f.store.get_task(t.id).await.unwrap().unwrap();
    assert_eq!(task.delivery_stage, Some(DeliveryStage::Merged));
}
