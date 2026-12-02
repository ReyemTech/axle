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
use axle::service::delivery::merge::MergeError;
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
        self.state
            .delivery
            .merge_from_ui(t.id, self.state.merger.as_deref())
            .await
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
