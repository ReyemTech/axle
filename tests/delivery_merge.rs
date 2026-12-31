//! **Merge PR** from the task page (`DeliveryService::merge_from_ui`) against the scripted
//! GitHub stub: readiness is checked again before the merge, the head is guarded with `sha`,
//! the repository's merge method is used, and every refusal merges nothing.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::github::client::{MergeMethod, MergeRefused};
use axle::domain::{
    Actor, Address, CiState, DeliveryStage, Importance, Message, MessageId, MessageKind, PrState,
    Project, SessionId, Severity, Task, TaskEventKind,
};
use axle::http::AppState;
use axle::service::delivery::merge::{MergeError, MergeOutcome};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask};
use axle::settings::SettingScope;
use axle::store::{CiWrite, NewFinding, PrKey, PrSnapshot, ReviewWrite, SnapshotWrite, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const KEY: &str = "github.com/acme/web";
const PULL: &str = "/repos/acme/web/pulls/12";
const REPO: &str = "/repos/acme/web";
const MERGE: &str = "/repos/acme/web/pulls/12/merge-async";
const GHES_PULL: &str = "/api/v3/repos/acme/web/pulls/12";
const GHES_REPO: &str = "/api/v3/repos/acme/web";

struct Fx {
    stub: GithubStub,
    store: Arc<dyn Store>,
    _db: Option<common::TempDb>,
    state: AppState,
    owner: Resolved,
    project: Project,
}

async fn fx_with(merge_token: Option<&str>) -> Fx {
    fx_with_api(merge_token, false).await
}

async fn fx_with_api(merge_token: Option<&str>, ghes: bool) -> Fx {
    let (store, db) = common::sqlite_store().await;
    fx_on(store, Some(db), merge_token, ghes).await
}

/// The server's `AppState` on `store`, reading GitHub at `url`.
fn state_on(
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    url: &str,
    merge_token: Option<&str>,
) -> AppState {
    let merge_token = merge_token.map(str::to_string);
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("r0k".into()),
        "AXL_GITHUB_MERGE_TOKEN" => merge_token.clone(),
        "AXL_GITHUB_API_URL" => Some(url.to_string()),
        _ => None,
    })
    .unwrap();
    AppState::new(store, clock, config)
}

async fn fx_on(
    store: Arc<dyn Store>,
    db: Option<common::TempDb>,
    merge_token: Option<&str>,
    ghes: bool,
) -> Fx {
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = if ghes {
        format!("{}/api/v3", stub.url)
    } else {
        stub.url.clone()
    };
    let state = state_on(store, clock.clone(), &url, merge_token);
    // The server's own store, so the tests' writes reach its settings cache.
    let store = state.store.clone();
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

async fn fx_ghes() -> Fx {
    fx_with_api(Some("w0k"), true).await
}

#[tokio::test]
async fn an_unowned_human_created_stack_command_reaches_the_human_once() {
    let f = fx_with(None).await;
    let task = f
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: f.project.id,
                title: "Unowned stacked PR".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    f.state
        .delivery
        .link_pr(
            Caller::Human,
            task.id,
            "https://github.com/acme/web/pull/12",
        )
        .await
        .unwrap();
    let pr = f.store.task_pr(task.id).await.unwrap().unwrap();

    // A lost attempt may have written the task-thread note before it routed the fallback.
    // That note must not suppress the separately keyed human inbox message.
    let subject = "Register stacked PR #12 as a GitHub stack";
    f.store
        .insert_message(
            &Message {
                id: MessageId::new(),
                project_id: Some(task.project_id),
                from: Actor::Human,
                to: Address::Task(task.id),
                subject: Some(subject.into()),
                body: "previous stack command note".into(),
                importance: Importance::Normal,
                task_id: Some(task.id),
                reply_to: None,
                created_at: T0,
                kind: MessageKind::System,
                options: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();

    for _ in 0..2 {
        f.state
            .delivery
            .engine_stack_command(
                &task,
                &pr,
                "gh stack init --base main feat/a feat/b && gh stack submit",
                Some(T0),
            )
            .await
            .unwrap();
    }

    let thread = f.store.task_thread(task.id).await.unwrap();
    assert_eq!(
        thread
            .iter()
            .filter(|m| m.subject.as_deref() == Some(subject))
            .count(),
        1
    );
    assert_eq!(
        thread
            .iter()
            .filter(|m| m.to == Address::Human
                && m.subject.as_deref()
                    == Some("Coordinator: Register stacked PR #12 as a GitHub stack"))
            .count(),
        1
    );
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
                    opened_at: None,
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
            MergeOutcome::Pending { .. } => panic!("pending, not merged"),
            MergeOutcome::Failed { .. } => panic!("failed, not merged"),
        })
    }

    /// **Merge PR**, whatever it did.
    async fn submit(&self, t: &Task) -> Result<MergeOutcome, MergeError> {
        self.state
            .delivery
            .merge_from_ui(t.id, self.state.merger.as_deref())
            .await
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
    StubResponse::ok(json!({ "status": "merged", "details": { "sha": "abc123" } }))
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
    assert_eq!(
        body,
        json!({ "sha": "aa1", "merge_method": "merge", "merge_action": "default" })
    );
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

    // A 409 that omits the documented async-request UUID is not proof the head moved.
    f.github(
        "aa1",
        "clean",
        StubResponse::json(409, json!({ "message": "Head branch was modified" })),
    );
    let err = f.merge(&t).await.unwrap_err();
    assert!(
        matches!(
            err,
            MergeError::Refused(MergeRefused::Gh(
                axle::delivery::github::client::GhError::Decode
            ))
        ),
        "{err}"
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

    // Ready by Axle's last poll; GitHub's branch rules route it into the queue.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github(
        "aa1",
        "blocked",
        StubResponse::ok(json!({ "status": "enqueued", "details": { "state": "QUEUED" } })),
    );
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Queued(q) if q.state.as_deref() == Some("QUEUED")
    ));
    assert_eq!(methods_sent(&f), ["merge"]);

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
                next_counted: None,
                recount: None,
                repo: "acme/web".into(),
                codex_commits: vec![],
                codex_clean_commits: vec![],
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
async fn unknown_merge_settings_use_the_default_method_once() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub
        .get(REPO, vec![StubResponse::ok(json!({ "name": "web" }))]);
    f.stub.on("PUT", MERGE, vec![merged()]);
    let m = f.merge(&t).await.unwrap();
    assert_eq!(m.method, MergeMethod::Merge);
    assert_eq!(methods_sent(&f), ["merge"]);
    let events = f.store.task_events(t.id).await.unwrap();
    let e = events
        .iter()
        .find(|e| e.kind == TaskEventKind::MergedFromUi)
        .unwrap();
    assert_eq!(e.payload.as_ref().unwrap()["method"], "merge");

    // A 405 is an ordinary refusal; it never triggers a synchronous fallback.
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
async fn unknown_merge_settings_retry_only_a_structured_method_rejection() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub
        .get(REPO, vec![StubResponse::ok(json!({"name": "web"}))]);
    f.stub.on(
        "PUT",
        MERGE,
        vec![
            StubResponse::json(422, json!({
                "message": "Validation Failed",
                "errors": [{"resource": "PullRequest", "field": "merge_method", "code": "invalid"}]
            })),
            merged(),
        ],
    );
    let m = f.merge(&t).await.unwrap();
    assert_eq!(m.method, MergeMethod::Squash);
    assert_eq!(methods_sent(&f), ["merge", "squash"]);

    // Once GitHub accepts the request, even a pending result is terminal for this call.
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub
        .get(REPO, vec![StubResponse::ok(json!({"name": "web"}))]);
    let uuid = "00000000-0000-4000-8000-000000000987";
    f.stub.on(
        "PUT",
        MERGE,
        vec![StubResponse::json(202, json!({"uuid": uuid}))],
    );
    f.stub.get(
        &format!("{MERGE}/{uuid}"),
        vec![StubResponse::ok(
            json!({"status": "pending", "details": {}}),
        )],
    );
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Pending { number: 12, .. }
    ));
    assert_eq!(methods_sent(&f), ["merge"]);
}

#[tokio::test]
async fn failed_async_merge_is_not_recorded_as_merged() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "clean", merged());
    f.stub.get(REPO, vec![StubResponse::ok(json!({}))]);
    f.stub.on(
        "PUT",
        MERGE,
        vec![StubResponse::ok(json!({
            "status": "failed", "details": { "message": "checks failed" }
        }))],
    );
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Failed { number: 12 }
    ));
    assert!(
        !f.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .any(|e| matches!(
                e.kind,
                TaskEventKind::MergedFromUi | TaskEventKind::QueuedFromUi
            ))
    );
}

#[tokio::test]
async fn pending_async_merge_is_not_recorded_as_merged_or_queued() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000789";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &format!("{MERGE}/{uuid}"),
        vec![StubResponse::ok(json!({
            "status": "pending", "details": { "uuid": uuid }
        }))],
    );
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Pending { number: 12, uuid: pending_uuid } if pending_uuid == uuid
    ));
    assert!(
        f.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .all(|e| !matches!(
                e.kind,
                TaskEventKind::MergedFromUi | TaskEventKind::QueuedFromUi
            ))
    );
}

#[tokio::test]
async fn pending_merge_survives_restart_and_checks_the_same_request() {
    let f = fx().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000790";
    let result = format!("{MERGE}/{uuid}");
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &result,
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::ok(json!({ "status": "failed" })),
        ],
    );
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Pending { uuid: pending_uuid, .. } if pending_uuid == uuid
    ));
    assert_eq!(f.puts().len(), 1);

    let Fx {
        stub, _db, state, ..
    } = f;
    let config = state.config.as_ref().clone();
    let clock = state.clock.clone();
    drop(state);
    let store = axle::store::open_store(&common::sqlite_backend(_db.as_ref().unwrap()))
        .await
        .unwrap();
    let restarted = AppState::new(store, clock, config);
    stub.clear();
    assert!(matches!(
        restarted
            .delivery
            .merge_from_ui(task.id, restarted.merger.as_deref())
            .await
            .unwrap(),
        MergeOutcome::Pending { uuid: pending_uuid, .. } if pending_uuid == uuid
    ));
    assert!(matches!(
        restarted
            .delivery
            .merge_from_ui(task.id, restarted.merger.as_deref())
            .await
            .unwrap(),
        MergeOutcome::Failed { number: 12 }
    ));
    let requests = stub.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| { request.method == "GET" && request.path_and_query == result })
    );
    assert!(
        restarted
            .store
            .pending_pr_merge(task.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        restarted
            .store
            .task_events(task.id)
            .await
            .unwrap()
            .iter()
            .any(|event| event.kind == TaskEventKind::MergeFailedFromUi)
    );
}

#[tokio::test]
async fn ghes_queue_required_pr_is_enqueued_with_an_expected_head() {
    let f = fx_ghes().await;
    let task = f.linked("blocked", CiState::Passing).await;
    f.allow(true).await;
    let graphql = "/api/graphql";
    f.stub
        .get(GHES_PULL, vec![StubResponse::ok(live("aa1", "blocked"))]);
    f.stub.on_as(
        "POST",
        graphql,
        "Bearer r0k",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"mergeQueue": {"id": "MQ_main"}}}
        }))],
    );
    f.stub.on_as(
        "POST",
        graphql,
        "Bearer w0k",
        vec![StubResponse::ok(json!({
            "data": {"enqueuePullRequest": {"mergeQueueEntry": {
                "id": "MQE_1", "position": 2, "state": "QUEUED"
            }}}
        }))],
    );

    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Queued(q) if q.number == 12 && q.position == Some(2) && q.state.as_deref() == Some("QUEUED")
    ));
    let requests = f.stub.requests();
    assert!(
        requests.iter().all(|request| request.method != "PUT"),
        "queue-required PRs must not use the synchronous merge endpoint"
    );
    let read = requests
        .iter()
        .find(|request| {
            request.method == "POST" && request.authorization.as_deref() == Some("Bearer r0k")
        })
        .unwrap();
    let read_body: Value = serde_json::from_str(&read.body).unwrap();
    assert!(read_body["query"].as_str().unwrap().contains("mergeQueue"));
    assert_eq!(read_body["variables"]["branch"], "main");
    let enqueue = requests
        .iter()
        .find(|request| {
            request.method == "POST" && request.authorization.as_deref() == Some("Bearer w0k")
        })
        .unwrap();
    let enqueue_body: Value = serde_json::from_str(&enqueue.body).unwrap();
    assert!(
        enqueue_body["query"]
            .as_str()
            .unwrap()
            .contains("expectedHeadOid")
    );
    assert_eq!(
        enqueue_body["variables"],
        json!({ "id": "PR_kwDOacme12", "head": "aa1" })
    );
    let event = f
        .store
        .task_events(task.id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.kind == TaskEventKind::QueuedFromUi)
        .unwrap();
    assert_eq!(event.payload.as_ref().unwrap()["head_sha"], "aa1");
}

#[tokio::test]
async fn ghes_clean_pr_without_queue_uses_synchronous_merge() {
    let f = fx_ghes().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.stub
        .get(GHES_PULL, vec![StubResponse::ok(live("aa1", "clean"))]);
    f.stub.get(
        GHES_REPO,
        vec![StubResponse::ok(json!({
            "allow_merge_commit": true,
            "allow_squash_merge": true,
            "allow_rebase_merge": false
        }))],
    );
    f.stub.on(
        "PUT",
        "/api/v3/repos/acme/web/pulls/12/merge",
        vec![StubResponse::ok(json!({ "merged": true, "sha": "cafe" }))],
    );

    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Merged(merged) if merged.number == 12
    ));
    let requests = f.stub.requests();
    assert!(requests.len() >= 3);
    assert!(requests.iter().any(|request| {
        request.method == "PUT" && request.path_and_query == "/api/v3/repos/acme/web/pulls/12/merge"
    }));
    assert!(requests.iter().all(|request| request.method != "POST"));
}

#[tokio::test]
async fn ghes_unrelated_sync_405_does_not_enqueue() {
    let f = fx_ghes().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.stub
        .get(GHES_PULL, vec![StubResponse::ok(live("aa1", "clean"))]);
    f.stub.get(
        GHES_REPO,
        vec![StubResponse::ok(json!({ "allow_merge_commit": true }))],
    );
    f.stub.on(
        "PUT",
        "/api/v3/repos/acme/web/pulls/12/merge",
        vec![StubResponse::json(
            405,
            json!({ "message": "Pull Request is not mergeable" }),
        )],
    );

    assert!(matches!(
        f.submit(&task).await,
        Err(MergeError::Refused(MergeRefused::NotMergeable))
    ));
    assert!(
        f.stub
            .requests()
            .iter()
            .all(|request| request.method != "POST")
    );
}

#[tokio::test]
async fn existing_request_persists_and_records_githubs_accepted_options() {
    let f = fx().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000796";
    let accepted_head = "b".repeat(40);
    f.github(
        "aa1",
        "clean",
        StubResponse::json(
            409,
            json!({
                "uuid": uuid,
                "details": {
                    "merge_method": "squash",
                    "expected_head_sha": accepted_head,
                }
            }),
        ),
    );
    let result = format!("{MERGE}/{uuid}");
    f.stub.get(
        &result,
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::ok(json!({ "status": "merged", "details": { "sha": "cafe" } })),
        ],
    );

    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Pending { uuid: pending_uuid, .. } if pending_uuid == uuid
    ));
    let pending = f.store.pending_pr_merge(task.id).await.unwrap().unwrap();
    assert_eq!(pending.uuid, uuid);
    assert_eq!(pending.head_sha, accepted_head);
    assert_eq!(pending.method, MergeMethod::Squash);

    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Merged(merged) if merged.method == MergeMethod::Squash
    ));
    let event = f
        .store
        .task_events(task.id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.kind == TaskEventKind::MergedFromUi)
        .unwrap();
    assert_eq!(event.payload.as_ref().unwrap()["head_sha"], accepted_head);
    assert_eq!(event.payload.as_ref().unwrap()["method"], "squash");
    assert_eq!(f.puts().len(), 1);
}

#[tokio::test]
async fn pending_request_survives_a_failed_status_check_and_can_enqueue() {
    let f = fx().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000791";
    let result = format!("{MERGE}/{uuid}");
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &result,
        vec![
            StubResponse::status(503),
            StubResponse::ok(json!({
                "status": "enqueued",
                "details": { "position": 2, "state": "QUEUED" }
            })),
        ],
    );
    assert!(matches!(
        f.submit(&task).await,
        Err(MergeError::PendingResult(_))
    ));
    assert_eq!(f.puts().len(), 1);
    f.stub.clear();
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Queued(queued) if queued.number == 12 && queued.position == Some(2)
    ));
    let requests = f.stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path_and_query, result);
    assert!(f.store.pending_pr_merge(task.id).await.unwrap().is_none());
    assert!(
        f.store
            .task_events(task.id)
            .await
            .unwrap()
            .iter()
            .any(|event| event.kind == TaskEventKind::QueuedFromUi)
    );
}

#[tokio::test]
async fn expired_pending_result_reconciles_queued_pr_without_submitting_again() {
    let f = fx().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000793";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    let result = format!("{MERGE}/{uuid}");
    f.stub.get(
        &result,
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::status(404),
        ],
    );
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));
    f.stub
        .get(PULL, vec![StubResponse::ok(live("aa1", "clean"))]);
    f.stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": {
                "mergeQueueEntry": {"state": "QUEUED"}
            }}}
        }))],
    );
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Queued(q) if q.number == 12 && q.state.as_deref() == Some("QUEUED")
    ));
    assert_eq!(
        f.puts().len(),
        1,
        "reconciliation must not submit another merge"
    );
    assert!(f.store.pending_pr_merge(task.id).await.unwrap().is_none());
    assert!(
        f.store
            .task_events(task.id)
            .await
            .unwrap()
            .iter()
            .any(|event| { event.kind == TaskEventKind::QueuedFromUi })
    );
}

#[tokio::test]
async fn expired_pending_result_records_a_merge_that_already_finished() {
    let f = fx().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000794";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    let result = format!("{MERGE}/{uuid}");
    f.stub.get(
        &result,
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::status(404),
        ],
    );
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));
    f.stub.get(PULL, vec![StubResponse::ok(live_merged())]);
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Merged(m) if m.number == 12
    ));
    assert_eq!(
        f.puts().len(),
        1,
        "reconciliation must not submit another merge"
    );
    assert!(f.store.pending_pr_merge(task.id).await.unwrap().is_none());
    assert!(
        f.store
            .task_events(task.id)
            .await
            .unwrap()
            .iter()
            .any(|event| { event.kind == TaskEventKind::MergedFromUi })
    );
}

#[tokio::test]
async fn expired_pending_result_clears_only_after_successful_reconciliation() {
    let f = fx().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000795";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    let result = format!("{MERGE}/{uuid}");
    f.stub.get(
        &result,
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::status(404),
        ],
    );
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));

    f.stub.get(PULL, vec![StubResponse::status(503)]);
    assert!(matches!(f.submit(&task).await, Err(MergeError::Read(_))));
    assert!(f.store.pending_pr_merge(task.id).await.unwrap().is_some());
    assert_eq!(f.puts().len(), 1);

    f.stub
        .get(PULL, vec![StubResponse::ok(live("aa1", "clean"))]);
    f.stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
        }))],
    );
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Failed { number: 12 }
    ));
    assert!(f.store.pending_pr_merge(task.id).await.unwrap().is_none());
    assert_eq!(
        f.puts().len(),
        1,
        "reconciliation must not resubmit the request"
    );
}

#[tokio::test]
async fn pending_merge_records_success_for_the_original_request() {
    let f = fx().await;
    let task = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000792";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        REPO,
        vec![StubResponse::ok(json!({
            "allow_merge_commit": false, "allow_squash_merge": true
        }))],
    );
    f.stub.get(
        PULL,
        vec![
            StubResponse::ok(live("aa1", "clean")),
            StubResponse::ok(live_merged()),
        ],
    );
    f.stub.get(
        &format!("{MERGE}/{uuid}"),
        vec![StubResponse::ok(json!({ "status": "pending" })), merged()],
    );
    assert!(matches!(
        f.submit(&task).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));

    let merged = f.merge(&task).await.unwrap();
    assert_eq!(merged.method, MergeMethod::Squash);
    assert_eq!(f.puts().len(), 1);
    assert!(f.store.pending_pr_merge(task.id).await.unwrap().is_none());
    assert_eq!(
        f.store.task_pr(task.id).await.unwrap().unwrap().state,
        PrState::Merged
    );
    let events = f.store.task_events(task.id).await.unwrap();
    let event = events
        .iter()
        .find(|event| event.kind == TaskEventKind::MergedFromUi)
        .unwrap();
    assert_eq!(event.payload.as_ref().unwrap()["head_sha"], "aa1");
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
                    opened_at: None,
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
                next_counted: None,
                recount: None,
                repo: "acme/web".into(),
                codex_commits: vec![],
                codex_clean_commits: vec![],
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
                opened_at: None,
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
    f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/13/merge-async",
        vec![merged()],
    );
    assert_eq!(f.merge(&t).await.unwrap().number, 13);
    // The merge is on the PR rows at once; the engine's `stage_merged` rule moves the stage
    // on its next pass (the UI nudges it).
    let prs = f.store.task_prs(&[t.id]).await.unwrap();
    assert!(
        prs.iter().all(|p| p.state == axle::domain::PrState::Merged),
        "{prs:?}"
    );
}

/// Two replicas on one Postgres database get **Merge PR** for one task at once: GitHub is
/// asked to merge once. The second waits on the task's cluster lock, then finds the task
/// merged instead of submitting again.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_replicas_merge_one_pr_once() {
    let (store, schema) = common::pg_store().await;
    let admin = schema.admin_pool().await;
    let runtime = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect_with(schema.options_as(common::APP_ROLE))
        .await
        .unwrap();
    let other: Arc<dyn Store> = Arc::new(
        axle::store::postgres::PostgresStore::from_pools(&admin, runtime)
            .await
            .unwrap(),
    );
    admin.close().await;
    let outcome = common::catch_body(async move {
        let f = fx_on(store, None, Some("w0k"), false).await;
        let t = f.linked("clean", CiState::Passing).await;
        f.allow(true).await;
        // The merge answer is slow, so the two requests overlap.
        f.github("aa1", "clean", merged().delay(400));
        // GitHub reads the PR open, then merged once the merge went through.
        f.stub.get(
            PULL,
            vec![
                StubResponse::ok(live("aa1", "clean")),
                StubResponse::ok(live_merged()),
            ],
        );
        let b = state_on(
            other,
            Arc::new(TestClock::new(T0)),
            &f.stub.url,
            Some("w0k"),
        );
        let (one, two) = tokio::join!(
            f.submit(&t),
            b.delivery.merge_from_ui(t.id, b.merger.as_deref())
        );
        let merged_count = [&one, &two]
            .iter()
            .filter(|r| matches!(r, Ok(MergeOutcome::Merged(_))))
            .count();
        assert_eq!(f.puts().len(), 1, "GitHub was asked to merge once");
        assert_eq!(
            f.stub.max_in_flight(),
            1,
            "the second replica reached GitHub only after the first finished"
        );
        assert_eq!(merged_count, 1, "{one:?} / {two:?}");
        let refused = if one.is_ok() { two } else { one };
        assert!(
            matches!(refused, Err(MergeError::NoPr | MergeError::Finished)),
            "the second finds the PR merged: {refused:?}"
        );
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

const QUEUE_PARAMS: &str = "Custom merge params are not supported when merging via a merge queue";

impl Fx {
    /// A merge queue on `main`, and GitHub's answer to an enqueue (queued at `position`).
    fn queue(&self, position: i64) {
        self.stub.on(
            "POST",
            "/graphql",
            vec![StubResponse::ok(json!({
                "data": {"repository": {"mergeQueue": {"id": "MQ_main"}}}
            }))],
        );
        self.stub.on_body(
            "POST",
            "/graphql",
            "enqueuePullRequest",
            vec![StubResponse::ok(json!({
                "data": {"enqueuePullRequest": {"mergeQueueEntry": {
                    "id": "MQE_1", "position": position, "state": "QUEUED"
                }}}
            }))],
        );
    }

    fn enqueues(&self) -> Vec<Value> {
        self.posts()
            .into_iter()
            .filter(|r| r.body.contains("enqueuePullRequest"))
            .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["variables"].clone())
            .collect()
    }
}

#[tokio::test]
async fn a_merge_queue_base_is_enqueued_without_merge_params() {
    let f = fx().await;
    let t = f.linked("blocked", CiState::Passing).await;
    f.allow(true).await;
    f.github("aa1", "blocked", merged());
    f.queue(2);
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Queued(q) if q.number == 12 && q.position == Some(2)
    ));
    assert!(
        f.puts().is_empty(),
        "no async request: the queue takes no merge parameters"
    );
    assert_eq!(
        f.enqueues(),
        [json!({ "id": "PR_kwDOacme12", "head": "aa1" })]
    );
    assert!(
        f.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == TaskEventKind::QueuedFromUi)
    );
}

#[tokio::test]
async fn a_queue_refusing_merge_params_from_the_ui_is_followed_by_one_enqueue() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000437";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &format!("{MERGE}/{uuid}"),
        vec![StubResponse::ok(
            json!({ "status": "failed", "details": { "message": QUEUE_PARAMS } }),
        )],
    );
    f.queue(1);
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Queued(q) if q.number == 12 && q.position == Some(1)
    ));
    assert_eq!(f.puts().len(), 1);
    assert_eq!(
        f.enqueues(),
        [json!({ "id": "PR_kwDOacme12", "head": "aa1" })]
    );
    assert!(f.store.pending_pr_merge(t.id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_failed_ui_request_records_githubs_words() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000438";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &format!("{MERGE}/{uuid}"),
        vec![StubResponse::ok(
            json!({ "status": "failed", "details": { "message": "Base branch was modified" } }),
        )],
    );
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Failed { number: 12 }
    ));
    assert!(f.enqueues().is_empty(), "another failure is not a queue's");
    let events = f.store.task_events(t.id).await.unwrap();
    let e = events
        .iter()
        .find(|e| e.kind == TaskEventKind::MergeFailedFromUi)
        .unwrap();
    assert_eq!(
        e.note.as_deref(),
        Some("GitHub could not merge PR #12: Base branch was modified")
    );
}

#[tokio::test]
async fn the_queue_fallback_checks_the_ui_gates_again() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000439";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &format!("{MERGE}/{uuid}"),
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::ok(json!({ "status": "failed", "details": { "message": QUEUE_PARAMS } })),
        ],
    );
    f.queue(1);
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));
    // CI went red at the same head while the request was pending.
    f.store
        .set_ci(&CiWrite {
            task: t.id,
            repo: "acme/web".into(),
            number: 12,
            head_sha: "aa1".into(),
            state: CiState::Failing,
            failing: vec![],
            note: None,
            now: f.state.clock.now(),
        })
        .await
        .unwrap();
    assert!(matches!(f.submit(&t).await, Err(MergeError::NotReady(_))));
    assert!(f.enqueues().is_empty(), "nothing enqueued past a red CI");
    assert!(f.store.pending_pr_merge(t.id).await.unwrap().is_none());
}

#[tokio::test]
async fn the_queue_fallback_sends_nothing_for_a_cancelled_task() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000440";
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &format!("{MERGE}/{uuid}"),
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::ok(json!({ "status": "failed", "details": { "message": QUEUE_PARAMS } })),
        ],
    );
    f.queue(1);
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));
    f.state.tasks.cancel(Caller::Human, t.id).await.unwrap();
    assert!(matches!(f.submit(&t).await, Err(MergeError::Finished)));
    assert!(
        f.enqueues().is_empty(),
        "nothing enqueued for a cancelled task"
    );
    assert!(f.store.pending_pr_merge(t.id).await.unwrap().is_none());
}

/// A pending request whose PR was closed meanwhile is settled by the background check from
/// GitHub's answer, also after Merge PR was turned off: recorded as failed, its pending row
/// gone, never checked again.
#[tokio::test]
async fn the_background_check_settles_a_closed_prs_request_after_merge_pr_is_off() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000796";
    let result = format!("{MERGE}/{uuid}");
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &result,
        vec![StubResponse::ok(json!({ "status": "pending" }))],
    );
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));
    f.store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/web".into(),
                number: 12,
                state: PrState::Closed,
                title: "Change".into(),
                head_ref: "feat/x".into(),
                head_sha: "aa1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            f.state.clock.now(),
        )
        .await
        .unwrap();
    f.stub.clear();
    f.stub.get(
        &result,
        vec![StubResponse::ok(
            json!({ "status": "failed", "details": { "message": "closed" } }),
        )],
    );
    // Turning Merge PR off stops new requests, not the follow-up of this one.
    f.allow(false).await;
    f.state
        .delivery
        .check_pending_merges(f.state.merger.as_deref())
        .await
        .unwrap();
    assert!(f.store.pending_pr_merge(t.id).await.unwrap().is_none());
    assert!(
        f.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == TaskEventKind::MergeFailedFromUi)
    );
    assert!(f.stub.requests().iter().all(|r| r.method == "GET"));
    // Nothing pending: the next pass checks nothing.
    assert!(
        f.state
            .delivery
            .check_pending_merge(t.id, f.state.merger.as_deref())
            .await
            .unwrap()
            .is_none()
    );
}

/// A pending request GitHub fails because the merge queue refused its parameters is not
/// followed by an enqueue once Merge PR was turned off: that would be a new request.
#[tokio::test]
async fn the_queue_fallback_sends_nothing_once_merge_pr_is_off() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let uuid = "00000000-0000-4000-8000-000000000797";
    let result = format!("{MERGE}/{uuid}");
    f.github(
        "aa1",
        "clean",
        StubResponse::json(202, json!({ "uuid": uuid })),
    );
    f.stub.get(
        &result,
        vec![StubResponse::ok(json!({ "status": "pending" }))],
    );
    assert!(matches!(
        f.submit(&t).await.unwrap(),
        MergeOutcome::Pending { .. }
    ));
    f.stub.clear();
    f.stub.get(
        &result,
        vec![StubResponse::ok(json!({
            "status": "failed",
            "details": { "message": "Merge queue does not support merge parameters" }
        }))],
    );
    f.allow(false).await;
    assert!(matches!(
        f.state
            .delivery
            .check_pending_merge(t.id, f.state.merger.as_deref())
            .await,
        Err(MergeError::Off)
    ));
    assert!(f.posts().is_empty(), "no enqueue");
    assert!(f.store.pending_pr_merge(t.id).await.unwrap().is_none());
}

/// GitHub retargeted the PR onto an open PR's branch since Axle's last read: nothing is
/// sent, and the new base is recorded so the page judges it again.
#[tokio::test]
async fn a_pr_retargeted_onto_an_open_parent_merges_nothing() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    let parent = f
        .state
        .tasks
        .create(
            Caller::Agent(&f.owner),
            NewTask {
                project_id: f.project.id,
                title: "parent".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    f.state
        .delivery
        .link_pr(
            Caller::Agent(&f.owner),
            parent.id,
            "https://github.com/acme/web/pull/11",
        )
        .await
        .unwrap();
    f.store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/web".into(),
                number: 11,
                state: PrState::Open,
                title: "Parent".into(),
                head_ref: "feat/parent".into(),
                head_sha: "cc1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            f.state.clock.now(),
        )
        .await
        .unwrap();
    let mut retargeted = live("aa1", "clean");
    retargeted["base"]["ref"] = json!("feat/parent");
    f.stub.get(PULL, vec![StubResponse::ok(retargeted)]);
    match f.submit(&t).await {
        Err(MergeError::NotReady(why)) => assert_eq!(
            why,
            ["Stacked on #11, which hasn't merged yet. Merge that one first."]
        ),
        other => panic!("{other:?}"),
    }
    assert!(f.puts().is_empty() && f.posts().is_empty());
    let pr = f.store.task_pr(t.id).await.unwrap().unwrap();
    assert_eq!(pr.base_ref.as_deref(), Some("feat/parent"));
}

impl Fx {
    /// The engine's stored snapshot of open PR #`number` (head `head`), linked to no task.
    async fn unlinked_open(&self, number: i64, head: &str) {
        let key = PrKey {
            forge: "github".into(),
            // The engine's host for the API URL the server reads (the stub's).
            host: axle::delivery::engine::github::github_host(&self.stub.url),
            repo_path: "acme/web".into(),
            number,
        };
        let snapshot = json!({ "change": {
            "source_branch": head, "cross_repository": false, "target_branch": "main"
        } });
        self.store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: "dd1",
                base_sha: "base0",
                state: "open",
                draft: false,
                ci: "passing",
                merge_state: "clean",
                patch_hash: None,
                snapshot: &snapshot,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: self.state.clock.now(),
            })
            .await
            .unwrap();
    }
}

/// A PR stacked on an open PR no task links (the engine's stored snapshot of it): Merge
/// PR says so and sends nothing.
#[tokio::test]
async fn a_pr_stacked_on_an_unlinked_open_pr_merges_nothing() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.unlinked_open(11, "feat/parent").await;
    f.stub
        .get(PARENT, vec![StubResponse::ok(parent_live("open"))]);
    let mut stacked = live("aa1", "clean");
    stacked["base"]["ref"] = json!("feat/parent");
    f.stub.get(PULL, vec![StubResponse::ok(stacked)]);
    match f.submit(&t).await {
        Err(MergeError::NotReady(why)) => assert_eq!(
            why,
            ["Stacked on #11, which hasn't merged yet. Merge that one first."]
        ),
        other => panic!("{other:?}"),
    }
    assert!(f.puts().is_empty() && f.posts().is_empty());
    let pr = f.store.task_pr(t.id).await.unwrap().unwrap();
    assert_eq!(pr.base_ref.as_deref(), Some("feat/parent"));
}

/// A base that is no open PR's head (another branch has an unlinked open PR) is no stack:
/// the PR merges into it.
#[tokio::test]
async fn a_base_no_pr_heads_still_merges() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.unlinked_open(11, "feat/elsewhere").await;
    f.github("aa1", "clean", merged());
    let mut based = live("aa1", "clean");
    based["base"]["ref"] = json!("release/1.x");
    f.stub.get(PULL, vec![StubResponse::ok(based)]);
    f.merge(&t).await.unwrap();
    assert_eq!(f.puts().len(), 1);
}

/// An unlinked parent whose stored snapshot is stale (GitHub reads it closed now, and no
/// repository read has dropped the snapshot) does not hold the merge back.
#[tokio::test]
async fn a_stale_unlinked_parent_snapshot_does_not_block() {
    let f = fx().await;
    let t = f.linked("clean", CiState::Passing).await;
    f.allow(true).await;
    f.unlinked_open(11, "feat/parent").await;
    f.stub
        .get(PARENT, vec![StubResponse::ok(parent_live("closed"))]);
    f.github("aa1", "clean", merged());
    let mut stacked = live("aa1", "clean");
    stacked["base"]["ref"] = json!("feat/parent");
    f.stub.get(PULL, vec![StubResponse::ok(stacked)]);
    f.merge(&t).await.unwrap();
    assert_eq!(f.puts().len(), 1);
}

const PARENT: &str = "/repos/acme/web/pulls/11";

/// GitHub's view of PR #11 (head `feat/parent`) in `state`.
fn parent_live(state: &str) -> Value {
    json!({
        "number": 11, "state": state, "title": "Parent",
        "merged_at": null, "merge_commit_sha": null,
        "head": { "ref": "feat/parent", "sha": "dd1" },
        "base": { "ref": "main", "repo": { "default_branch": "main" } },
    })
}
