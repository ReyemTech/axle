//! The per-rule cutover, old-poller side, against the scripted GitHub stub: with the default
//! settings the poller acts as before; once a rule is set to `engine` (and the engine runs)
//! the poller skips that rule's action but keeps observing; switching back hands the rule to
//! the poller again without repeating what was done; the kill switch
//! (`AXL_ENGINE_RULES_FORCE_POLLER=1`) puts every rule back on the poller.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::delivery::github::poller::{LogSink, Poller};
use axle::domain::{CiState, DeliveryStage, MessageKind, Project, SessionId, Task, TaskStatus};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask};
use axle::settings::SettingScope;
use axle::store::Store;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const KEY: &str = "github.com/acme/web";
const LIST: &str = "/repos/acme/web/pulls?state=all&sort=updated&direction=desc&per_page=50";
const HEAD: &str = "aa11bb22cc33dd44";
const OLD: &str = "99ff88ee77dd66cc";
const URL: &str = "https://github.com/acme/web/pull/12";
const COMMENTS: &str = "/repos/acme/web/issues/12/comments";

/// Who owns the rule under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Nothing set: the poller acts.
    Default,
    /// The rule set to `engine` and the engine running.
    Engine,
    /// The rule set to `engine`, but `AXL_ENGINE_RULES_FORCE_POLLER=1`.
    KillSwitch,
}

const MODES: [Mode; 3] = [Mode::Default, Mode::Engine, Mode::KillSwitch];

fn pull(sha: &str, merged: bool) -> Value {
    json!({
        "number": 12,
        "state": if merged { "closed" } else { "open" },
        "title": "Change 12",
        "html_url": URL,
        "merged_at": merged.then_some("2026-11-28T09:55:00Z"),
        "merge_commit_sha": merged.then_some("abc123"),
        "head": { "ref": "feat/x", "sha": sha },
        "base": { "ref": "main", "repo": { "default_branch": "main" } },
        "mergeable": true,
        "mergeable_state": "clean",
    })
}

fn gql(head: &str, reviews: Value, threads: Value) -> StubResponse {
    let n = threads.as_array().map_or(0, Vec::len);
    StubResponse::ok(json!({ "data": { "repository": { "pullRequest": {
        "state": "OPEN", "isDraft": false, "headRefOid": head,
        "author": { "login": "agent" },
        "reviews": { "nodes": reviews },
        "comments": { "nodes": [] },
        "reviewThreads": { "totalCount": n, "pageInfo": { "hasNextPage": false }, "nodes": threads }
    }}}}))
}

fn codex_review(sha: &str) -> Value {
    json!([{ "state": "COMMENTED", "author": { "login": "chatgpt-codex-connector" },
             "commit": { "oid": sha } }])
}

fn thread(resolved: bool) -> Value {
    json!({ "isResolved": resolved, "isOutdated": false,
            "comments": { "nodes": [{ "createdAt": "2026-11-28T09:30:00Z" }] } })
}

/// No review yet: nothing completes.
fn unreviewed(head: &str) -> StubResponse {
    gql(head, json!([]), json!([]))
}

fn clean() -> StubResponse {
    gql(HEAD, codex_review(HEAD), json!([thread(true)]))
}

fn resolved_findings_on(sha: &str) -> StubResponse {
    gql(HEAD, codex_review(sha), json!([thread(true)]))
}

struct Fx {
    stub: GithubStub,
    store: Arc<dyn Store>,
    _db: common::TempDb,
    clock: Arc<TestClock>,
    state: AppState,
    poller: Arc<Poller>,
    owner: Resolved,
    project: Project,
}

async fn fx(mode: Mode, rules: &[&str]) -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("t0k".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        "AXL_ENGINE_RULES_FORCE_POLLER" => (mode == Mode::KillSwitch).then(|| "1".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let sink: LogSink = Arc::new(|_| {});
    let creds = Arc::new(StaticToken(Some(SecretToken::new("t0k".into()))));
    let client = GithubClient::new(stub.url.clone(), creds, store.clone(), clock.clone());
    let poller = Arc::new(Poller::new(&state, client, sink));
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
        .set_stages(
            &project,
            vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
            ],
        )
        .await
        .unwrap();
    let f = Fx {
        stub,
        store,
        _db: db,
        clock,
        state,
        poller,
        owner,
        project,
    };
    if mode != Mode::Default {
        f.state.delivery.cutover().set_engine_running(true);
        f.own(rules, "engine").await;
    }
    f
}

impl Fx {
    async fn own(&self, rules: &[&str], owner: &str) {
        let map: serde_json::Map<String, Value> = rules
            .iter()
            .map(|r| (r.to_string(), json!(owner)))
            .collect();
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            SettingScope::Project(self.project.id),
            "delivery.engine_rules",
            &Value::Object(map),
        )
        .await
        .unwrap();
    }

    async fn linked(&self) -> Task {
        let t = self
            .state
            .tasks
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    title: "task 12".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, t.id).await.unwrap();
        self.state
            .delivery
            .link_pr(Caller::Agent(&self.owner), t.id, URL)
            .await
            .unwrap()
    }

    /// An open PR #12 at `sha`; `ci` is the check-run conclusion; `review` the GraphQL answers.
    fn open_pr(&self, sha: &str, ci: &str, review: Vec<StubResponse>) {
        self.stub
            .get(LIST, vec![StubResponse::ok(json!([pull(sha, false)]))]);
        self.stub.get(
            "/repos/acme/web/pulls/12",
            vec![StubResponse::ok(pull(sha, false))],
        );
        self.stub.get(
            &format!("/repos/acme/web/commits/{sha}/check-runs?per_page=100"),
            vec![StubResponse::ok(json!({ "check_runs": [
                { "name": "test", "status": "completed", "conclusion": ci }
            ]}))],
        );
        self.stub.get(
            &format!("/repos/acme/web/commits/{sha}/status?per_page=100"),
            vec![StubResponse::ok(
                json!({ "state": "pending", "statuses": [] }),
            )],
        );
        for p in [
            "/repos/acme/web/pulls/12/reviews?per_page=100",
            "/repos/acme/web/pulls/12/comments?sort=created&direction=desc&per_page=100",
            "/repos/acme/web/issues/12/comments?per_page=100",
            "/repos/acme/web/pulls/12/files?per_page=100",
        ] {
            self.stub.get(p, vec![StubResponse::ok(json!([]))]);
        }
        self.stub.on("POST", "/graphql", review);
        self.stub.on(
            "POST",
            COMMENTS,
            vec![StubResponse::json(201, json!({ "id": 1 }))],
        );
    }

    async fn cycles(&self, n: usize) {
        for _ in 0..n {
            self.poller.cycle().await;
            self.clock.advance(time::Duration::minutes(8));
        }
    }

    async fn notes(&self, t: &Task, prefix: &str) -> usize {
        self.store
            .task_thread(t.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter(|m| m.subject.as_deref().is_some_and(|s| s.starts_with(prefix)))
            .count()
    }

    fn posted(&self) -> usize {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path_and_query == COMMENTS)
            .count()
    }

    async fn task(&self, t: &Task) -> Task {
        self.store.get_task(t.id).await.unwrap().unwrap()
    }
}

/// The poller acts unless the rule is on the engine.
fn acts(mode: Mode) -> bool {
    mode != Mode::Engine
}

#[tokio::test]
async fn poller_skips_ci_note() {
    for mode in MODES {
        let f = fx(mode, &["ci_note"]).await;
        let t = f.linked().await;
        f.open_pr(HEAD, "failure", vec![unreviewed(HEAD)]);
        f.cycles(3).await;
        assert_eq!(
            f.notes(&t, "CI failing on PR #12").await,
            usize::from(acts(mode)),
            "{mode:?}"
        );
        // The CI state is written whoever owns the note.
        let pr = f.store.task_pr(t.id).await.unwrap().unwrap();
        assert_eq!(pr.ci_state, CiState::Failing, "{mode:?}");
        if mode == Mode::Engine {
            // Back to the poller: the head it already saw failing is not noted again (the
            // engine owned that note); the next failing head is.
            f.own(&["ci_note"], "poller").await;
            f.cycles(2).await;
            assert_eq!(f.notes(&t, "CI failing on PR #12").await, 0);
            f.open_pr(OLD, "failure", vec![unreviewed(OLD)]);
            f.cycles(3).await;
            assert_eq!(f.notes(&t, "CI failing on PR #12").await, 1);
        }
    }
}

#[tokio::test]
async fn poller_skips_findings_note() {
    for mode in MODES {
        let f = fx(mode, &["findings_note"]).await;
        let t = f.linked().await;
        f.open_pr(HEAD, "success", vec![unreviewed(HEAD)]);
        f.stub.get(
            "/repos/acme/web/pulls/12/comments?sort=created&direction=desc&per_page=100",
            vec![StubResponse::ok(json!([{
                "id": 501, "user": { "login": "bob" }, "body": "rename this",
                "path": "src/a.rs", "line": 3
            }]))],
        );
        f.cycles(3).await;
        assert_eq!(
            f.notes(&t, "New review comments on PR #12").await,
            usize::from(acts(mode)),
            "{mode:?}"
        );
        // The cursor moves either way, so a switch back does not note it again.
        let pr = f.store.task_pr(t.id).await.unwrap().unwrap();
        assert_eq!(pr.review_comment_cursor, 501, "{mode:?}");
        if mode == Mode::Engine {
            f.own(&["findings_note"], "poller").await;
            f.cycles(2).await;
            assert_eq!(f.notes(&t, "New review comments on PR #12").await, 0);
        }
    }
}

#[tokio::test]
async fn poller_still_notes_a_reply_in_an_existing_thread() {
    // The engine reads only each thread's first comment: a reviewer's reply in an existing
    // thread is noted by the poller even while the engine owns `findings_note`; a new
    // thread is the engine's.
    for mode in MODES {
        let f = fx(mode, &["findings_note"]).await;
        let t = f.linked().await;
        f.open_pr(HEAD, "success", vec![unreviewed(HEAD)]);
        f.stub.get(
            "/repos/acme/web/pulls/12/comments?sort=created&direction=desc&per_page=100",
            vec![StubResponse::ok(json!([{
                "id": 502, "user": { "login": "bob" }, "body": "still not renamed",
                "path": "src/a.rs", "line": 3, "in_reply_to_id": 501
            }]))],
        );
        f.cycles(3).await;
        assert_eq!(
            f.notes(&t, "New review comments on PR #12").await,
            1,
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn poller_skips_review_request() {
    for mode in MODES {
        let f = fx(mode, &["review_round"]).await;
        let t = f.linked().await;
        // Keep the task claimed: completion would stop the rounds.
        axle::service::settings::set(
            &*f.store,
            f.clock.now(),
            SettingScope::Project(f.project.id),
            "delivery.auto_complete",
            &json!(false),
        )
        .await
        .unwrap();
        f.open_pr(HEAD, "success", vec![resolved_findings_on(OLD)]);
        // Codex's review of OLD, as the REST read shows it: a round to follow up.
        f.stub.get(
            "/repos/acme/web/pulls/12/reviews?per_page=100",
            vec![StubResponse::ok(json!([{ "id": 30,
                "user": { "login": "chatgpt-codex-connector[bot]" },
                "state": "COMMENTED", "commit_id": OLD }]))],
        );
        f.cycles(4).await;
        assert_eq!(f.posted(), usize::from(acts(mode)), "{mode:?}");
        let pr = f.store.task_pr(t.id).await.unwrap().unwrap();
        assert_eq!(
            pr.review_marks.requested_head.is_some(),
            acts(mode),
            "{mode:?}"
        );
        if mode == Mode::Engine {
            f.own(&["review_round"], "poller").await;
            f.cycles(3).await;
            assert_eq!(f.posted(), 1, "back on the poller, it asks once");
        }
    }
}

#[tokio::test]
async fn poller_skips_conflict_note() {
    for mode in MODES {
        let f = fx(mode, &["conflict_note"]).await;
        let t = f.linked().await;
        f.open_pr(HEAD, "success", vec![clean()]);
        let mut dirty = pull(HEAD, false);
        dirty["mergeable_state"] = json!("dirty");
        dirty["mergeable"] = json!(false);
        f.stub
            .get("/repos/acme/web/pulls/12", vec![StubResponse::ok(dirty)]);
        f.cycles(3).await;
        assert_eq!(
            f.notes(&t, "PR #12 conflicts with main").await,
            usize::from(acts(mode)),
            "{mode:?}"
        );
        // The episode is recorded either way.
        let events = f.store.task_events(t.id).await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == axle::domain::TaskEventKind::PrConflict),
            "{mode:?}"
        );
        if mode == Mode::Engine {
            f.own(&["conflict_note"], "poller").await;
            f.cycles(2).await;
            assert_eq!(
                f.notes(&t, "PR #12 conflicts with main").await,
                0,
                "the episode on this head was recorded; it is not noted again"
            );
        }
    }
}

#[tokio::test]
async fn poller_skips_clean_completion() {
    for mode in MODES {
        let f = fx(mode, &["auto_complete"]).await;
        let t = f.linked().await;
        f.open_pr(HEAD, "success", vec![clean()]);
        f.cycles(3).await;
        let want = if acts(mode) {
            TaskStatus::Delivering
        } else {
            TaskStatus::Claimed
        };
        assert_eq!(f.task(&t).await.status, want, "{mode:?}");
        if mode == Mode::Engine {
            f.own(&["auto_complete"], "poller").await;
            f.cycles(2).await;
            assert_eq!(
                f.task(&t).await.status,
                TaskStatus::Delivering,
                "back on the poller, the clean head completes it"
            );
        }
    }
}

#[tokio::test]
async fn poller_skips_merge_completion_and_stage() {
    for (rule, mode) in [
        ("stage_merged", Mode::Default),
        ("stage_merged", Mode::Engine),
        ("auto_complete", Mode::Engine),
        ("stage_merged", Mode::KillSwitch),
    ] {
        let f = fx(mode, &[rule]).await;
        let t = f.linked().await;
        let merged = pull(HEAD, true);
        f.stub
            .get(LIST, vec![StubResponse::ok(json!([merged.clone()]))]);
        f.stub
            .get("/repos/acme/web/pulls/12", vec![StubResponse::ok(merged)]);
        f.cycles(2).await;
        let now = f.task(&t).await;
        let stage_acts = !(rule == "stage_merged" && mode == Mode::Engine);
        let complete_acts = !(rule == "auto_complete" && mode == Mode::Engine);
        let stages = f.store.task_stages(t.id).await.unwrap();
        assert_eq!(
            stages.iter().any(|r| r.stage == DeliveryStage::Merged),
            stage_acts,
            "{rule} {mode:?}"
        );
        assert_eq!(
            now.status != TaskStatus::Claimed,
            complete_acts,
            "{rule} {mode:?}: {:?}",
            now.status
        );
    }
}
