//! `delivery.auto_complete` end to end against the scripted GitHub stub: the poller completes a
//! claimed task once its PR is clean on the head (CI green, reviewed, no unresolved review
//! threads) or merged, and sends a delivering task back to its owner when a later review
//! leaves new findings on the head before merge. Also the conflict wake: a PR that starts
//! conflicting with its base wakes the owner once per head and episode.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::delivery::github::poller::{LogSink, Poller};
use axle::domain::{
    DeliveryStage, MessageKind, Project, SessionId, Task, TaskEventKind, TaskStatus,
};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask};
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

/// GraphQL's review state of PR #12.
fn gql(head: &str, reviews: Value, comments: Value, threads: Value) -> StubResponse {
    let n = threads.as_array().map_or(0, Vec::len);
    StubResponse::ok(json!({ "data": { "repository": { "pullRequest": {
        "state": "OPEN", "isDraft": false, "headRefOid": head,
        "author": { "login": "agent" },
        "reviews": { "nodes": reviews },
        "comments": { "nodes": comments },
        "reviewThreads": { "totalCount": n, "pageInfo": { "hasNextPage": false }, "nodes": threads }
    }}}}))
}

fn codex_review(sha: &str) -> Value {
    json!([{ "state": "COMMENTED", "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
             "commit": { "oid": sha } }])
}

fn thread(resolved: bool, at: &str) -> Value {
    json!({ "isResolved": resolved, "isOutdated": false,
            "comments": { "nodes": [{ "createdAt": at }] } })
}

/// A clean head: a Codex review on it, every thread resolved.
fn clean() -> StubResponse {
    gql(
        HEAD,
        codex_review(HEAD),
        json!([]),
        json!([thread(true, "2026-11-28T09:30:00Z")]),
    )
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

async fn fx(stages: &[DeliveryStage]) -> Fx {
    fx_on(stages, |s| s).await
}

/// `fx` with the store `wrap` makes of the test database (a `PausingStore`, say).
async fn fx_on(
    stages: &[DeliveryStage],
    wrap: impl FnOnce(Arc<dyn Store>) -> Arc<dyn Store>,
) -> Fx {
    fx_build(stages, wrap, true).await
}

/// `fx` with a read token only (`merge: false`): Axle cannot post on PRs.
async fn fx_build(
    stages: &[DeliveryStage],
    wrap: impl FnOnce(Arc<dyn Store>) -> Arc<dyn Store>,
    merge: bool,
) -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let store = wrap(store);
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("t0k".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let creds: Arc<dyn axle::delivery::github::credentials::GithubCredentials> = if merge {
        Arc::new(StaticToken(Some(SecretToken::new("t0k".into()))))
    } else {
        Arc::new(axle::delivery::github::credentials::PurposeTokens {
            read: Some(SecretToken::new("t0k".into())),
            merge: None,
        })
    };
    let client = GithubClient::new(stub.url.clone(), creds, store.clone(), clock.clone());
    let sink: LogSink = Arc::new(|_| {});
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
        .set_stages(&project, stages.to_vec())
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

impl Fx {
    async fn claimed(&self) -> Task {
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
        t
    }

    /// A claimed task with PR #12 reported.
    async fn linked(&self) -> Task {
        let t = self.claimed().await;
        self.state
            .delivery
            .link_pr(Caller::Agent(&self.owner), t.id, URL)
            .await
            .unwrap()
    }

    /// A task its agent completed into `delivering` with PR #12.
    async fn delivering(&self) -> Task {
        let t = self.claimed().await;
        let done = self
            .state
            .tasks
            .complete(
                &self.owner,
                t.id,
                Completion {
                    summary: "shipped".into(),
                    links: vec![URL.into()],
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Delivering);
        done
    }

    /// An open PR #12 at `sha` with green CI and no REST reviews; `review` is the GraphQL
    /// answer.
    fn open_pr(&self, sha: &str, review: Vec<StubResponse>) {
        self.stub
            .get(LIST, vec![StubResponse::ok(json!([pull(sha, false)]))]);
        self.stub.get(
            "/repos/acme/web/pulls/12",
            vec![StubResponse::ok(pull(sha, false))],
        );
        self.stub.get(
            &format!("/repos/acme/web/commits/{sha}/check-runs?per_page=100"),
            vec![StubResponse::ok(json!({ "check_runs": [
                { "name": "test", "status": "completed", "conclusion": "success" }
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
    }

    fn merged_pr(&self) {
        let merged = pull(HEAD, true);
        self.stub
            .get(LIST, vec![StubResponse::ok(json!([merged.clone()]))]);
        self.stub
            .get("/repos/acme/web/pulls/12", vec![StubResponse::ok(merged)]);
    }

    async fn cycle(&self) {
        self.poller.cycle().await;
        self.clock.advance(time::Duration::minutes(2));
    }

    async fn auto_complete(&self, on: bool) {
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            SettingScope::Project(self.project.id),
            "delivery.auto_complete",
            &json!(on),
        )
        .await
        .unwrap();
    }

    async fn task(&self, t: &Task) -> Task {
        self.store.get_task(t.id).await.unwrap().unwrap()
    }

    async fn subjects(&self, t: &Task) -> Vec<String> {
        self.store
            .task_thread(t.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter_map(|m| m.subject)
            .collect()
    }

    async fn count(&self, t: &Task, subject: &str) -> usize {
        self.subjects(t)
            .await
            .iter()
            .filter(|s| s.as_str() == subject)
            .count()
    }

    fn graphql_reads(&self) -> usize {
        self.stub
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path_and_query == "/graphql")
            .count()
    }

    async fn kinds(&self, t: &Task) -> Vec<TaskEventKind> {
        self.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .map(|e| e.kind)
            .collect()
    }
}

const CLEAN: &str = "Auto-completed: review clean, CI green";
const MERGED: &str = "Auto-completed: PR merged";
const BACK: &str = "Back to claimed: new review findings on PR #12";

async fn stages_fx() -> Fx {
    fx(&[
        DeliveryStage::InPr,
        DeliveryStage::Merged,
        DeliveryStage::Released,
    ])
    .await
}

#[tokio::test]
async fn a_clean_pr_completes_its_claimed_task_once() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.open_pr(HEAD, vec![clean()]);
    f.cycle().await; // reads the PR and its CI
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    f.cycle().await; // CI is green: the review state is read and the task completes
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Delivering);
    assert_eq!(now.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(
        now.owner_session_id,
        Some(f.owner.session.id),
        "the owner is kept"
    );
    assert_eq!(f.count(&t, CLEAN).await, 1);
    let events = f.store.task_events(t.id).await.unwrap();
    let done = events
        .iter()
        .rev()
        .find(|e| e.kind == TaskEventKind::Done)
        .unwrap();
    let payload = done.payload.as_ref().unwrap();
    assert_eq!(payload["links"], json!([URL]));
    assert_eq!(payload["auto"], "clean_pr");
    assert_eq!(payload["delivering"], "in_pr");
    assert!(done.note.as_deref().unwrap().contains(URL));

    // Polling the same state again changes nothing, and a delivering PR without new review
    // activity is not read again.
    let reads = f.graphql_reads();
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
    assert_eq!(f.count(&t, CLEAN).await, 1);
    assert_eq!(f.graphql_reads(), reads);
}

#[tokio::test]
async fn a_codex_receipt_counts_as_the_review() {
    let f = stages_fx().await;
    let t = f.linked().await;
    let receipt = json!([{ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
        "body": "<!-- codex-review-receipt:v1 -->\n\nCodex Review: Didn't find any major issues.\n\n**Reviewed commit:** `aa11bb22cc`" }]);
    f.open_pr(HEAD, vec![gql(HEAD, json!([]), receipt, json!([]))]);
    f.cycle().await;
    f.cycle().await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
}

#[tokio::test]
async fn only_the_head_counts() {
    let f = stages_fx().await;
    let t = f.linked().await;
    // GitHub's head moved past the one whose CI Axle read, then a review of an older commit.
    f.open_pr(
        HEAD,
        vec![
            gql(OLD, codex_review(OLD), json!([]), json!([])),
            gql(HEAD, codex_review(OLD), json!([]), json!([])),
        ],
    );
    for _ in 0..4 {
        f.cycle().await;
    }
    assert!(f.graphql_reads() >= 2);
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    assert!(f.subjects(&t).await.iter().all(|s| s != CLEAN));
}

#[tokio::test]
async fn an_unresolved_thread_holds_it_until_resolved() {
    let f = stages_fx().await;
    let t = f.linked().await;
    let open = gql(
        HEAD,
        codex_review(HEAD),
        json!([]),
        json!([thread(false, "2026-11-28T09:30:00Z")]),
    );
    f.open_pr(HEAD, vec![open.clone(), open]);
    f.cycle().await;
    f.cycle().await;
    f.cycle().await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    // The agent resolves the thread; no REST read shows it, the next verdict does.
    f.stub.on("POST", "/graphql", vec![clean()]);
    f.cycle().await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
}

#[tokio::test]
async fn a_blocked_task_with_a_clean_pr_is_untouched() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.state
        .tasks
        .block(&f.owner, t.id, "waiting on the human")
        .await
        .unwrap();
    f.open_pr(HEAD, vec![clean()]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Blocked);
    assert_eq!(f.graphql_reads(), 0, "nothing could move: nothing is read");
}

#[tokio::test]
async fn the_setting_off_leaves_it_claimed() {
    let f = stages_fx().await;
    f.auto_complete(false).await;
    let t = f.linked().await;
    f.open_pr(HEAD, vec![clean()]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    assert_eq!(
        f.graphql_reads(),
        0,
        "Codex reviewed nothing yet: no review round to read for"
    );
}

/// Makes the owner's session wakeable: heartbeating and idle for the last 10 s.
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

async fn review_wakes(f: &Fx) -> u32 {
    wakes(f, axle::domain::WakeTrigger::ReviewActivity).await
}

async fn wakes(f: &Fx, trigger: axle::domain::WakeTrigger) -> u32 {
    f.store
        .count_wake_attempts(&axle::store::AttemptQuery {
            kind: axle::domain::WakeKind::Wake,
            outcome: axle::domain::WakeOutcome::Sent,
            session: Some(f.owner.session.id),
            task: None,
            from_agent: None,
            triggers: Some(vec![trigger]),
            since: T0 - time::Duration::days(1),
            per_prompt: false,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_later_finding_sends_it_back_to_its_owner_once() {
    let f = stages_fx().await;
    let t = f.delivering().await; // completed at 10:00
    // A thread left open before the completion, and one a later review opened.
    let findings = gql(
        HEAD,
        codex_review(HEAD),
        json!([]),
        json!([
            thread(false, "2026-11-28T09:30:00Z"),
            thread(false, "2026-11-28T10:01:00Z")
        ]),
    );
    f.open_pr(HEAD, vec![findings]);
    f.cycle().await; // reads the PR's head
    idle_owner(&f).await;
    f.cycle().await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Claimed);
    assert_eq!(now.owner_session_id, Some(f.owner.session.id));
    assert!(now.lease_expires_at.is_some());
    assert_eq!(now.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(f.count(&t, BACK).await, 1);
    let kinds = f.kinds(&t).await;
    assert!(kinds.contains(&TaskEventKind::Done), "history is kept");
    assert_eq!(kinds.last(), Some(&TaskEventKind::Reopened));
    assert_eq!(review_wakes(&f).await, 1, "the owner is woken");

    // The same state again: still claimed, nothing more posted, not completed either.
    for _ in 0..3 {
        idle_owner(&f).await;
        f.cycle().await;
    }
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Claimed);
    assert_eq!(f.count(&t, BACK).await, 1);
    assert_eq!(f.count(&t, CLEAN).await, 0);
}

#[tokio::test]
async fn findings_left_open_at_completion_do_not_reopen() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.open_pr(
        HEAD,
        vec![gql(
            HEAD,
            codex_review(HEAD),
            json!([]),
            json!([thread(false, "2026-11-28T09:30:00Z")]),
        )],
    );
    f.cycle().await;
    f.cycle().await;
    assert_eq!(f.graphql_reads(), 1);
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
}

#[tokio::test]
async fn a_merge_completes_a_claimed_task() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.merged_pr();
    f.cycle().await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Delivering);
    assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(f.count(&t, MERGED).await, 1);
    f.cycle().await;
    assert_eq!(f.count(&t, MERGED).await, 1, "once");
}

#[tokio::test]
async fn a_merge_into_the_last_stage_finishes_it() {
    let f = fx(&[DeliveryStage::InPr, DeliveryStage::Merged]).await;
    let t = f.linked().await;
    f.merged_pr();
    f.cycle().await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Done);
    assert_eq!(f.count(&t, MERGED).await, 1);
}

#[tokio::test]
async fn a_merge_completes_a_blocked_task_too() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.state
        .tasks
        .block(&f.owner, t.id, "waiting on the merge")
        .await
        .unwrap();
    f.merged_pr();
    f.cycle().await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Delivering);
    assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert!(now.block.is_none());
}

#[tokio::test]
async fn a_merge_with_the_setting_off_only_records_the_stage() {
    let f = stages_fx().await;
    f.auto_complete(false).await;
    let t = f.linked().await;
    f.merged_pr();
    f.cycle().await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Claimed);
    assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert!(f.subjects(&t).await.iter().all(|s| s != MERGED));
}

#[tokio::test]
async fn a_merge_never_reopens() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.merged_pr();
    f.stub.on(
        "POST",
        "/graphql",
        vec![gql(
            HEAD,
            codex_review(HEAD),
            json!([]),
            json!([thread(false, "2026-11-28T10:01:00Z")]),
        )],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Delivering);
    assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert!(!f.kinds(&t).await.contains(&TaskEventKind::Reopened));
    assert_eq!(f.graphql_reads(), 0);
}

/// PR #12 open at `sha` as the single-PR endpoint reports it, with `mergeable_state` `word`.
fn pull_word(sha: &str, word: &str) -> StubResponse {
    let mut p = pull(sha, false);
    p["mergeable_state"] = json!(word);
    p["mergeable"] = match word {
        "dirty" => json!(false),
        "unknown" => Value::Null,
        _ => json!(true),
    };
    StubResponse::ok(p)
}

impl Fx {
    /// The single-PR reads, one per cycle, at `sha`.
    fn words(&self, sha: &str, words: &[&str]) {
        self.stub.get(
            "/repos/acme/web/pulls/12",
            words.iter().map(|w| pull_word(sha, w)).collect(),
        );
    }

    /// Runs one cycle per scripted word, the owner idle before each and ten minutes apart
    /// (so a wake's session reservation from the cycle before has lapsed).
    async fn cycles(&self, n: usize) {
        for _ in 0..n {
            idle_owner(self).await;
            self.cycle().await;
            self.clock.advance(time::Duration::minutes(8));
        }
    }
}

async fn conflict_wakes(f: &Fx) -> u32 {
    wakes(f, axle::domain::WakeTrigger::PrConflict).await
}

const CONFLICT: &str = "PR #12 conflicts with main";

#[tokio::test]
async fn a_conflict_wakes_the_owner_once_and_never_auto_completes() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.open_pr(HEAD, vec![clean()]);
    f.words(HEAD, &["dirty"]);
    f.cycles(4).await;
    assert_eq!(
        conflict_wakes(&f).await,
        1,
        "one wake, however often it is polled"
    );
    assert_eq!(f.count(&t, CONFLICT).await, 1);
    let note = f
        .store
        .task_thread(t.id)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.subject.as_deref() == Some(CONFLICT))
        .unwrap();
    assert!(
        note.body.contains("rebase onto it (never merge `main` in)"),
        "{}",
        note.body
    );
    // CI green and the review clean, but conflicting: not completed.
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    // The note is for the agent, who was woken: it does not need the human.
    let attention = f
        .store
        .human_attention(
            100,
            &axle::store::AttentionThresholds::all(axle::domain::Importance::Normal),
        )
        .await
        .unwrap();
    assert!(
        attention.iter().all(|m| m.task_id != Some(t.id)),
        "{attention:?}"
    );
}

#[tokio::test]
async fn a_cleared_conflict_resets_the_episode() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.auto_complete(false).await;
    f.open_pr(HEAD, vec![clean()]);
    f.words(HEAD, &["dirty", "clean", "dirty", "dirty"]);
    f.cycles(4).await;
    assert_eq!(conflict_wakes(&f).await, 2);
    assert_eq!(f.count(&t, CONFLICT).await, 2);
    let events = f.store.task_events(t.id).await.unwrap();
    let flips: Vec<bool> = events
        .iter()
        .filter(|e| e.kind == TaskEventKind::PrConflict)
        .map(|e| e.payload.as_ref().unwrap()["conflicting"] == true)
        .collect();
    assert_eq!(flips, [true, false, true]);
}

#[tokio::test]
async fn unknown_is_no_information() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.auto_complete(false).await;
    f.open_pr(HEAD, vec![clean()]);
    f.words(HEAD, &["unknown", "unknown"]);
    f.cycles(2).await;
    assert_eq!(conflict_wakes(&f).await, 0);
    // Unknown between two dirty reads neither clears nor restarts the episode.
    f.words(HEAD, &["dirty", "unknown", "dirty"]);
    f.cycles(3).await;
    assert_eq!(conflict_wakes(&f).await, 1);
    assert_eq!(f.count(&t, CONFLICT).await, 1);
}

#[tokio::test]
async fn a_new_head_still_conflicting_wakes_again() {
    let f = stages_fx().await;
    f.auto_complete(false).await;
    f.linked().await;
    f.open_pr(HEAD, vec![clean()]);
    f.words(HEAD, &["dirty"]);
    f.cycles(2).await;
    assert_eq!(conflict_wakes(&f).await, 1);
    f.open_pr(OLD, vec![clean()]);
    f.words(OLD, &["dirty"]);
    f.cycles(2).await;
    assert_eq!(conflict_wakes(&f).await, 2);
}

#[tokio::test]
async fn a_reopen_that_loses_a_race_is_tried_again() {
    let pausing: Arc<std::sync::Mutex<Option<Arc<common::pausing_store::PausingStore>>>> =
        Arc::default();
    let hold = pausing.clone();
    let f = fx_on(
        &[
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
        ],
        |s| {
            let p = common::pausing_store::PausingStore::new(s);
            *hold.lock().unwrap() = Some(p.clone());
            p
        },
    )
    .await;
    let pausing = pausing.lock().unwrap().clone().unwrap();
    let t = f.delivering().await;
    f.open_pr(
        HEAD,
        vec![gql(
            HEAD,
            codex_review(HEAD),
            json!([]),
            json!([thread(false, "2026-11-28T10:01:00Z")]),
        )],
    );
    f.cycle().await; // reads the PR's head
    // The reopen is held after the verdict was read; meanwhile the task is edited, which
    // moves its version, so the guarded reopen misses.
    let mut paused = pausing.pause_at("transition_task");
    let poller = f.poller.clone();
    let run = tokio::spawn(async move { poller.cycle().await });
    paused.reached().await;
    f.state
        .tasks
        .edit(&f.owner, t.id, Some("task 12, renamed".into()), None)
        .await
        .unwrap();
    paused.resume();
    run.await.unwrap();
    assert_eq!(
        f.task(&t).await.status,
        TaskStatus::Delivering,
        "the reopen lost the race"
    );
    assert_eq!(f.count(&t, BACK).await, 0);
    // Nothing changed on GitHub, yet the next cycle tries again and reopens.
    f.clock.advance(time::Duration::minutes(2));
    f.cycle().await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    assert_eq!(f.count(&t, BACK).await, 1);
}

/// `n` review threads opened before the completion, all unresolved.
fn old_threads(n: usize) -> Vec<Value> {
    (0..n)
        .map(|_| thread(false, "2026-11-28T09:30:00Z"))
        .collect()
}

#[tokio::test]
async fn a_finding_past_the_first_hundred_threads_reopens() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    let first = StubResponse::ok(json!({ "data": { "repository": { "pullRequest": {
        "state": "OPEN", "isDraft": false, "headRefOid": HEAD,
        "author": { "login": "agent" },
        "reviews": { "nodes": codex_review(HEAD) },
        "comments": { "nodes": [] },
        "reviewThreads": { "totalCount": 101,
            "pageInfo": { "hasNextPage": true, "endCursor": "c100" },
            "nodes": old_threads(100) }
    }}}}));
    let second = StubResponse::ok(json!({ "data": { "repository": { "pullRequest": {
        "reviewThreads": { "totalCount": 101,
            "pageInfo": { "hasNextPage": false, "endCursor": "c101" },
            "nodes": [thread(false, "2026-11-28T10:01:00Z")] }
    }}}}));
    f.open_pr(HEAD, vec![first, second]);
    f.cycle().await; // reads the PR's head
    f.cycle().await;
    let posts: Vec<String> = f
        .stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.body)
        .collect();
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert!(posts[1].contains("\"after\":\"c100\""), "{}", posts[1]);
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    assert_eq!(f.count(&t, BACK).await, 1);
}

#[tokio::test]
async fn a_merge_completion_that_loses_a_race_is_tried_again() {
    let pausing: Arc<std::sync::Mutex<Option<Arc<common::pausing_store::PausingStore>>>> =
        Arc::default();
    let hold = pausing.clone();
    // Merged is the last stage: once recorded, the task leaves the poller's work, so the
    // completion must not be left to a later cycle.
    let f = fx_on(&[DeliveryStage::InPr, DeliveryStage::Merged], |s| {
        let p = common::pausing_store::PausingStore::new(s);
        *hold.lock().unwrap() = Some(p.clone());
        p
    })
    .await;
    let pausing = pausing.lock().unwrap().clone().unwrap();
    let t = f.linked().await;
    // Only the single-PR read reports the merge (the list still shows it open), so one apply
    // in the cycle sees it: no later read in the same cycle would make up for a miss.
    f.merged_pr();
    f.stub
        .get(LIST, vec![StubResponse::ok(json!([pull(HEAD, false)]))]);
    // The completion is held after the Merged move; meanwhile the task is edited.
    let mut paused = pausing.pause_at("complete_task");
    let poller = f.poller.clone();
    let run = tokio::spawn(async move { poller.cycle().await });
    paused.reached().await;
    f.state
        .tasks
        .edit(&f.owner, t.id, Some("task 12, renamed".into()), None)
        .await
        .unwrap();
    paused.resume();
    run.await.unwrap();
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Done, "completed on a fresh read");
    assert_eq!(now.title, "task 12, renamed");
    assert_eq!(f.count(&t, MERGED).await, 1);
}

// Review rounds Axle requests itself (`service::delivery::review_rounds`).

const COMMENTS: &str = "/repos/acme/web/issues/12/comments";
const FILES: &str = "/repos/acme/web/pulls/12/files?per_page=100";

/// A Codex review with findings on `sha`, every thread resolved.
fn resolved_findings_on(sha: &str) -> StubResponse {
    gql(
        HEAD,
        codex_review(sha),
        json!([]),
        json!([thread(true, "2026-11-28T09:30:00Z")]),
    )
}

impl Fx {
    /// The comments Axle posted on PR #12.
    fn posted(&self) -> Vec<String> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path_and_query == COMMENTS)
            .map(|r| r.body)
            .collect()
    }

    fn accept_comments(&self) {
        self.stub.on(
            "POST",
            COMMENTS,
            vec![StubResponse::json(201, json!({ "id": 1 }))],
        );
    }

    async fn pr(&self, t: &Task) -> axle::domain::TaskPr {
        self.store.task_pr(t.id).await.unwrap().unwrap()
    }

    async fn max_rounds(&self, n: i64) {
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            SettingScope::Project(self.project.id),
            "review.max_rounds",
            &json!(n),
        )
        .await
        .unwrap();
    }
}

fn file(patch: &str) -> Value {
    json!([{ "filename": "src/a.rs", "status": "modified", "patch": patch }])
}

#[tokio::test]
async fn a_round_is_requested_once_per_head_after_resolved_findings() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    for _ in 0..4 {
        f.cycle().await;
    }
    let posted = f.posted();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert!(posted[0].contains("@codex review"));
    assert!(posted[0].contains("axl:review-request"));
    let pr = f.pr(&t).await;
    assert_eq!(pr.review_marks.requested_head.as_deref(), Some(HEAD));
    assert_eq!(
        pr.review_rounds, 2,
        "Codex's round on the old head and the pending one"
    );
    // The old head's review never completes the task, nor does the pending request.
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
}

#[tokio::test]
async fn no_round_is_requested_while_findings_are_unresolved_or_after_a_clean_round() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    let open = gql(
        HEAD,
        codex_review(OLD),
        json!([]),
        json!([thread(false, "2026-11-28T09:30:00Z")]),
    );
    f.open_pr(HEAD, vec![open]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.posted().is_empty(), "the findings are not resolved yet");
    let receipt = json!([{ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
        "body": format!("Codex Review: Didn't find any major issues.\n\nReviewed commit: `{OLD}`") }]);
    f.stub.on(
        "POST",
        "/graphql",
        vec![gql(HEAD, json!([]), receipt, json!([]))],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.posted().is_empty(), "the last round was clean");
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
}

#[tokio::test]
async fn no_round_is_requested_while_ci_fails() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    f.stub.get(
        &format!("/repos/acme/web/commits/{HEAD}/check-runs?per_page=100"),
        vec![StubResponse::ok(json!({ "check_runs": [
            { "name": "test", "status": "completed", "conclusion": "failure" }
        ]}))],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.posted().is_empty());
    assert_eq!(f.pr(&t).await.review_marks.requested_head, None);
}

#[tokio::test]
async fn without_a_write_token_the_agent_is_told_once_per_head() {
    let f = fx_build(&[DeliveryStage::InPr, DeliveryStage::Merged], |s| s, false).await;
    let t = f.linked().await;
    f.accept_comments();
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    for _ in 0..4 {
        f.cycle().await;
    }
    assert!(
        f.posted().is_empty(),
        "nothing is posted without the merge token"
    );
    assert_eq!(f.count(&t, "Review round needed on PR #12").await, 1);
    let pr = f.pr(&t).await;
    assert_eq!(pr.review_marks.wanted_head.as_deref(), Some(HEAD));
    assert_eq!(pr.review_marks.requested_head, None);
}

#[tokio::test]
async fn at_the_cap_one_note_is_posted_and_the_task_never_auto_completes() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    f.max_rounds(1).await;
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    for _ in 0..4 {
        f.cycle().await;
    }
    let posted = f.posted();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert!(
        posted[0].contains(
            "Review cap reached (1 of 1 rounds): Axle stops requesting reviews; the owner decides."
        ),
        "{}",
        posted[0]
    );
    assert!(posted[0].contains("axl:review-cap"));
    assert!(f.pr(&t).await.review_marks.cap_noted);
    // A clean review on the head later does not complete it: the owner decides.
    f.stub.on("POST", "/graphql", vec![clean()]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    assert_eq!(f.posted().len(), 1);
}

#[tokio::test]
async fn a_rebase_only_push_carries_the_review_forward() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    // Codex reviewed OLD with a finding still open: its patch hash is recorded.
    let findings = gql(
        OLD,
        codex_review(OLD),
        json!([]),
        json!([thread(false, "2026-11-28T09:30:00Z")]),
    );
    f.open_pr(OLD, vec![findings]);
    f.stub.get(
        FILES,
        vec![
            StubResponse::ok(file("@@ -1,2 +1,2 @@ fn a()\n ctx\n-old\n+new")),
            StubResponse::ok(file("@@ -11,2 +11,2 @@ fn a()\n ctx\n-old\n+new")),
        ],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.pr(&t).await.review_marks.diff_head.as_deref(), Some(OLD));
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    // Rebased onto a new base: the same patch at other lines, the thread resolved.
    let reviewed_old = gql(
        HEAD,
        codex_review(OLD),
        json!([]),
        json!([thread(true, "2026-11-28T09:30:00Z")]),
    );
    f.open_pr(HEAD, vec![reviewed_old]);
    f.stub.get(
        FILES,
        vec![StubResponse::ok(file(
            "@@ -11,2 +11,2 @@ fn a()\n ctx\n-old\n+new",
        ))],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.posted().is_empty(), "a rebase-only push asks for nothing");
    assert_eq!(f.pr(&t).await.review_marks.diff_head.as_deref(), Some(HEAD));
    assert_eq!(
        f.task(&t).await.status,
        TaskStatus::Delivering,
        "the carried review counts on the new head"
    );
}

#[tokio::test]
async fn a_pending_request_on_the_head_keeps_it_pending() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    for _ in 0..2 {
        f.cycle().await;
    }
    assert_eq!(f.posted().len(), 1);
    // A human approves the head before Codex answers: still pending.
    let approved = json!([
        { "state": "COMMENTED", "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
          "commit": { "oid": OLD } },
        { "state": "APPROVED", "authorAssociation": "OWNER",
          "author": { "__typename": "User", "login": "mario" }, "commit": { "oid": HEAD } }
    ]);
    f.stub.on(
        "POST",
        "/graphql",
        vec![gql(
            HEAD,
            approved,
            json!([]),
            json!([thread(true, "2026-11-28T09:30:00Z")]),
        )],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    // Codex answers the request with a clean receipt for the head: complete.
    let receipt = json!([{ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
        "body": format!("Codex Review: Didn't find any major issues.\n\nReviewed commit: `{HEAD}`") }]);
    f.stub.on(
        "POST",
        "/graphql",
        vec![gql(
            HEAD,
            codex_review(OLD),
            receipt,
            json!([thread(true, "2026-11-28T09:30:00Z")]),
        )],
    );
    for _ in 0..2 {
        f.cycle().await;
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
    assert_eq!(f.posted().len(), 1);
}

#[tokio::test]
async fn a_rebase_only_push_after_a_clean_round_still_completes() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    // Codex reviewed OLD clean while CI was still running on it (so nothing completed).
    let receipt = |sha: &str| {
        json!([{ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
            "body": format!("Codex Review: Didn't find any major issues.\n\nReviewed commit: `{sha}`") }])
    };
    f.open_pr(OLD, vec![gql(OLD, json!([]), receipt(OLD), json!([]))]);
    f.stub.get(
        FILES,
        vec![
            StubResponse::ok(file("@@ -1,2 +1,2 @@ fn a()\n ctx\n-old\n+new")),
            StubResponse::ok(file("@@ -21,2 +21,2 @@ fn a()\n ctx\n-old\n+new")),
        ],
    );
    // The REST read of the conversation shows the same receipt: Codex's round 1.
    let conversation = |sha: &str| {
        StubResponse::ok(json!([{ "id": 40,
            "user": { "login": "chatgpt-codex-connector[bot]" },
            "body": format!("Codex Review: Didn't find any major issues.\n\nReviewed commit: `{sha}`") }]))
    };
    f.stub.get(
        "/repos/acme/web/issues/12/comments?per_page=100",
        vec![conversation(OLD)],
    );
    f.auto_complete(false).await;
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.pr(&t).await.review_marks.diff_head.as_deref(), Some(OLD));
    // Rebased: the same patch at other lines, Codex's clean round still on OLD.
    f.auto_complete(true).await;
    f.open_pr(HEAD, vec![gql(HEAD, json!([]), receipt(OLD), json!([]))]);
    f.stub.get(
        "/repos/acme/web/issues/12/comments?per_page=100",
        vec![conversation(OLD)],
    );
    f.stub.get(
        FILES,
        vec![StubResponse::ok(file(
            "@@ -21,2 +21,2 @@ fn a()\n ctx\n-old\n+new",
        ))],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.posted().is_empty(), "a clean round asks for nothing");
    assert_eq!(f.pr(&t).await.review_marks.diff_head.as_deref(), Some(HEAD));
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
}

#[tokio::test]
async fn a_project_without_auto_complete_still_gets_its_rounds() {
    let f = stages_fx().await;
    f.auto_complete(false).await;
    let t = f.linked().await;
    f.accept_comments();
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    // Codex's review of OLD, as the REST read shows it: a round to follow up.
    f.stub.get(
        "/repos/acme/web/pulls/12/reviews?per_page=100",
        vec![StubResponse::ok(json!([{ "id": 30,
            "user": { "login": "chatgpt-codex-connector[bot]" },
            "state": "COMMENTED", "commit_id": OLD }]))],
    );
    for _ in 0..4 {
        f.cycle().await;
    }
    assert_eq!(f.posted().len(), 1);
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
}

#[tokio::test]
async fn the_cap_stops_auto_complete_without_a_write_token_too() {
    let f = fx_build(&[DeliveryStage::InPr, DeliveryStage::Merged], |s| s, false).await;
    let t = f.linked().await;
    f.accept_comments();
    f.max_rounds(1).await;
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    for _ in 0..3 {
        f.cycle().await;
    }
    let pr = f.pr(&t).await;
    assert!(pr.review_marks.cap_reached, "{:?}", pr.review_marks);
    assert!(!pr.review_marks.cap_noted, "nothing could be posted");
    assert!(f.posted().is_empty());
    // A clean review on the head later does not complete it: the owner decides.
    f.stub.on("POST", "/graphql", vec![clean()]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
}

#[tokio::test]
async fn a_request_for_a_head_the_branch_moved_past_stops_counting() {
    const NEW: &str = "77aa66bb55cc44dd";
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    let codex = |shas: &[&str]| {
        StubResponse::ok(json!(
            shas.iter()
                .enumerate()
                .map(|(i, sha)| json!({ "id": 30 + i as i64,
                "user": { "login": "chatgpt-codex-connector[bot]" },
                "state": "COMMENTED", "commit_id": sha }))
                .collect::<Vec<_>>()
        ))
    };
    let reviews = "/repos/acme/web/pulls/12/reviews?per_page=100";
    f.stub.get(reviews, vec![codex(&[OLD])]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.posted().len(), 1);
    assert_eq!(f.pr(&t).await.review_rounds, 2);
    // The branch moves on before Codex answers, and Codex reviews the new head.
    let threads = json!([thread(false, "2026-11-28T10:30:00Z")]);
    f.open_pr(NEW, vec![gql(NEW, codex_review(NEW), json!([]), threads)]);
    f.stub.get(reviews, vec![codex(&[OLD, NEW])]);
    for _ in 0..3 {
        f.cycle().await;
    }
    let pr = f.pr(&t).await;
    assert_eq!(
        pr.review_rounds, 2,
        "two commits reviewed; the request for {HEAD} is superseded"
    );
    assert_eq!(f.posted().len(), 1);
}

#[tokio::test]
async fn at_the_cap_a_rebase_only_push_waits_for_its_files_and_carries_forward() {
    let f = stages_fx().await;
    let t = f.linked().await;
    f.accept_comments();
    f.max_rounds(1).await;
    // Codex reviewed OLD (round 1 of 1) with a finding still open: its hash is recorded.
    let open = gql(
        OLD,
        codex_review(OLD),
        json!([]),
        json!([thread(false, "2026-11-28T09:30:00Z")]),
    );
    f.open_pr(OLD, vec![open]);
    f.stub.get(
        FILES,
        vec![StubResponse::ok(file(
            "@@ -1,2 +1,2 @@ fn a()\n ctx\n-old\n+new",
        ))],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.pr(&t).await.review_marks.diff_head.as_deref(), Some(OLD));
    // Rebased, thread resolved; the first read of the new head's files fails, so its
    // verdict arrives before its patch hash.
    f.open_pr(HEAD, vec![resolved_findings_on(OLD)]);
    f.stub.get(
        FILES,
        vec![
            StubResponse::json(422, json!({ "message": "try again" })),
            StubResponse::ok(file("@@ -31,2 +31,2 @@ fn a()\n ctx\n-old\n+new")),
        ],
    );
    for _ in 0..4 {
        f.cycle().await;
    }
    let pr = f.pr(&t).await;
    assert!(!pr.review_marks.cap_reached, "{:?}", pr.review_marks);
    assert!(
        f.posted().is_empty(),
        "no cap comment for a rebase-only push"
    );
    assert_eq!(pr.review_marks.diff_head.as_deref(), Some(HEAD));
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
}

// ---------------------------------------------------------------- auto-merge

/// GraphQL's review state of PR #12 at `HEAD` with GitHub's merge state, a merge-only
/// repository and one changed doc: what the auto-merge gate reads.
fn gql_merge(reviews: Value, merge_state: &str, decision: Option<&str>) -> StubResponse {
    gql_merge_at(HEAD, reviews, merge_state, decision, false)
}

/// `gql_merge` at `head`; `auto_merge`: the repository allows GitHub's auto-merge.
fn gql_merge_at(
    head: &str,
    reviews: Value,
    merge_state: &str,
    decision: Option<&str>,
    auto_merge: bool,
) -> StubResponse {
    StubResponse::ok(json!({ "data": { "repository": {
        "mergeCommitAllowed": true, "squashMergeAllowed": false, "rebaseMergeAllowed": false,
        "autoMergeAllowed": auto_merge, "viewerDefaultMergeMethod": "MERGE",
        "pullRequest": {
            "id": "PR_node12",
            "state": "OPEN", "isDraft": false, "headRefOid": head, "baseRefOid": "0123abcd",
            "mergeable": "MERGEABLE", "mergeStateStatus": merge_state,
            "reviewDecision": decision, "isMergeQueueEnabled": false,
            "title": "docs: explain auto-merge", "additions": 3, "deletions": 1,
            "author": { "__typename": "User", "login": "agent" },
            "files": { "totalCount": 1, "nodes": [{ "path": "docs/delivery.md" }] },
            "commits": { "nodes": [
                { "commit": { "author": { "user": { "login": "agent" } },
                              "committer": { "user": { "login": "agent" } } } }
            ]},
            "reviews": { "nodes": reviews },
            "comments": { "nodes": [] },
            "reviewThreads": { "totalCount": 0, "pageInfo": { "hasNextPage": false },
                               "nodes": [] }
        }
    }}}))
}

/// A review on the head by a GitHub App that is not the author.
fn bot_review() -> Value {
    bot_review_on(HEAD)
}

/// `bot_review` on `sha`.
fn bot_review_on(sha: &str) -> Value {
    json!([{ "state": "COMMENTED", "author": { "__typename": "Bot", "login": "coderabbitai" },
             "commit": { "oid": sha }, "comments": { "totalCount": 0 },
             "url": "https://github.com/acme/web/pull/12#pullrequestreview-1" }])
}

impl Fx {
    async fn auto_merge(&self, scope: &str) {
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            SettingScope::Project(self.project.id),
            "delivery.auto_merge",
            &json!(scope),
        )
        .await
        .unwrap();
    }

    /// GitHub's merge settings for the merge path and its merge answer.
    fn mergeable(&self) {
        self.stub.get(
            "/repos/acme/web",
            vec![StubResponse::ok(json!({
                "allow_merge_commit": true, "allow_squash_merge": false,
                "allow_rebase_merge": false
            }))],
        );
        self.stub.on(
            "PUT",
            "/repos/acme/web/pulls/12/merge-async",
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": { "sha": "abc123" } }),
            )],
        );
    }

    fn merge_puts(&self) -> Vec<common::github_stub::RecordedRequest> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "PUT")
            .collect()
    }

    async fn blockers(&self, t: &Task) -> Option<Vec<String>> {
        self.store.auto_merge_rows(t.id).await.unwrap()[0]
            .blockers
            .clone()
    }
}

#[tokio::test]
async fn auto_merge_is_off_by_default() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.mergeable();
    f.open_pr(HEAD, vec![gql_merge(bot_review(), "CLEAN", None)]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.merge_puts().is_empty(), "off: nothing is merged");
    assert_eq!(f.blockers(&t).await, None, "off: nothing is checked");
}

#[tokio::test]
async fn a_clean_pr_auto_merges_once_per_head() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.auto_merge("docs_test_ci").await;
    f.mergeable();
    f.open_pr(HEAD, vec![gql_merge(bot_review(), "CLEAN", None)]);
    for _ in 0..3 {
        f.cycle().await;
    }
    let puts = f.merge_puts();
    assert_eq!(puts.len(), 1, "{puts:?}");
    let body: Value = serde_json::from_str(&puts[0].body).unwrap();
    assert_eq!(body["sha"], HEAD, "only the head Axle judged");
    assert_eq!(body["merge_method"], "merge");
    let events = f.store.task_events(t.id).await.unwrap();
    let e = events
        .iter()
        .find(|e| e.kind == TaskEventKind::AutoMerged)
        .expect("history records the auto-merge");
    let payload = e.payload.as_ref().unwrap();
    assert_eq!(payload["auto"], "merge");
    assert!(
        payload["receipts"][0]
            .as_str()
            .unwrap()
            .starts_with("coderabbitai (GitHub review)"),
        "{payload}"
    );
    assert_eq!(f.count(&t, "PR #12 auto-merged").await, 1);
    let note = f
        .store
        .task_thread(t.id)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.subject.as_deref() == Some("PR #12 auto-merged"))
        .unwrap();
    assert!(note.body.contains("Reviews relied on"), "{}", note.body);
    assert_eq!(f.blockers(&t).await, Some(vec![]));
    // GitHub still shows the PR open at the same head: never a second attempt on it.
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.merge_puts().len(), 1);
}

#[tokio::test]
async fn github_blocked_is_shown_and_never_merged() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.auto_merge("all").await;
    f.mergeable();
    f.open_pr(
        HEAD,
        vec![gql_merge(bot_review(), "BLOCKED", Some("REVIEW_REQUIRED"))],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.merge_puts().is_empty());
    let why = f.blockers(&t).await.expect("checked");
    assert_eq!(why.len(), 1, "{why:?}");
    assert!(why[0].contains("approving review"), "{why:?}");
}

#[tokio::test]
async fn the_authors_own_review_does_not_auto_merge() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.auto_merge("all").await;
    f.mergeable();
    let own = json!([{ "state": "APPROVED", "authorAssociation": "OWNER",
                       "author": { "__typename": "User", "login": "agent" },
                       "commit": { "oid": HEAD }, "comments": { "totalCount": 0 } }]);
    f.open_pr(HEAD, vec![gql_merge(own, "CLEAN", None)]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.merge_puts().is_empty());
    let why = f.blockers(&t).await.expect("checked");
    assert_eq!(why.len(), 1, "{why:?}");
    assert!(why[0].starts_with("0 of 1 required review"), "{why:?}");
}

// ------------------------------------------------- auto-merge: updates, GitHub's auto-merge

const UPDATE: &str = "updatePullRequestBranch";
const NATIVE: &str = "enablePullRequestAutoMerge";

impl Fx {
    async fn set(&self, key: &str, value: Value) {
        axle::service::settings::set(
            &*self.store,
            self.clock.now(),
            SettingScope::Project(self.project.id),
            key,
            &value,
        )
        .await
        .unwrap();
    }

    /// The GraphQL mutations Axle sent whose text holds `name`, as JSON bodies.
    fn mutations(&self, name: &str) -> Vec<Value> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.path_and_query == "/graphql" && r.body.contains(name))
            .map(|r| serde_json::from_str(&r.body).unwrap())
            .collect()
    }

    fn mutation_answers(&self, name: &str, answer: StubResponse) {
        self.stub.on_body("POST", "/graphql", name, vec![answer]);
    }

    async fn row(&self, t: &Task) -> axle::store::AutoMergeRow {
        self.store.auto_merge_rows(t.id).await.unwrap().remove(0)
    }
}

fn mutation_ok() -> StubResponse {
    StubResponse::ok(json!({ "data": { "updatePullRequestBranch": { "pullRequest": {} } } }))
}

/// A PR behind its base at `OLD`, reviewed there, that Axle rebases; then GitHub's new head
/// `HEAD` with `patch` as its diff.
async fn rebased(f: &Fx, t: &Task, patch: &str) {
    f.auto_merge("all").await;
    f.mergeable();
    f.mutation_answers(UPDATE, mutation_ok());
    f.open_pr(
        OLD,
        vec![gql_merge_at(OLD, bot_review_on(OLD), "BEHIND", None, false)],
    );
    f.stub.get(
        FILES,
        vec![StubResponse::ok(file(
            "@@ -1,2 +1,2 @@ fn a()\n ctx\n-old\n+new",
        ))],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    let sent = f.mutations(UPDATE);
    assert_eq!(sent.len(), 1, "one update per head: {sent:?}");
    assert_eq!(sent[0]["variables"]["method"], "REBASE", "auto rebases");
    assert_eq!(sent[0]["variables"]["head"], OLD);
    assert_eq!(sent[0]["variables"]["id"], "PR_node12");
    assert!(f.merge_puts().is_empty(), "behind: never merged");
    assert_eq!(f.count(t, "PR #12 updated with main").await, 1);
    // GitHub rebased it: a new head, the review still on the old one.
    f.open_pr(
        HEAD,
        vec![gql_merge_at(HEAD, bot_review_on(OLD), "CLEAN", None, false)],
    );
    f.mutation_answers(UPDATE, mutation_ok());
    f.stub.get(FILES, vec![StubResponse::ok(file(patch))]);
    for _ in 0..4 {
        f.cycle().await;
    }
}

#[tokio::test]
async fn a_rebased_branch_keeps_its_reviews_only_with_the_same_patch() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    // The same change, at other lines.
    rebased(&f, &t, "@@ -31,2 +31,2 @@ fn a()\n ctx\n-old\n+new").await;
    let puts = f.merge_puts();
    assert_eq!(puts.len(), 1, "{:?}", f.blockers(&t).await);
    let body: Value = serde_json::from_str(&puts[0].body).unwrap();
    assert_eq!(body["sha"], HEAD);
    let receipts = f.row(&t).await.receipts.unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].reviewer, "coderabbitai");
    assert_eq!(receipts[0].sha, OLD, "carried over from the reviewed head");
    assert_eq!(
        receipts[0].url.as_deref(),
        Some("https://github.com/acme/web/pull/12#pullrequestreview-1")
    );
}

#[tokio::test]
async fn a_rebased_branch_with_another_patch_needs_a_new_review() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    rebased(&f, &t, "@@ -1,2 +1,2 @@ fn a()\n ctx\n-old\n+other").await;
    assert!(f.merge_puts().is_empty());
    let why = f.blockers(&t).await.unwrap();
    assert!(why[0].starts_with("0 of 1 required review"), "{why:?}");
    assert_eq!(f.row(&t).await.receipts, Some(vec![]));
}

#[tokio::test]
async fn a_conflicting_update_goes_back_to_the_owner_once() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.auto_merge("all").await;
    f.mergeable();
    f.mutation_answers(
        UPDATE,
        StubResponse::ok(json!({ "data": null, "errors": [
            { "type": "UNPROCESSABLE", "message": "Merge conflict between base and head" }
        ]})),
    );
    f.open_pr(HEAD, vec![gql_merge(bot_review(), "BEHIND", None)]);
    for _ in 0..4 {
        f.cycle().await;
    }
    assert_eq!(f.mutations(UPDATE).len(), 1, "never twice on one head");
    assert_eq!(f.count(&t, "PR #12 conflicts with main").await, 1);
    let why = f.blockers(&t).await.unwrap();
    assert_eq!(why.len(), 1, "{why:?}");
    assert!(
        why[0].starts_with("Axle could not update the branch with its base: the branch conflicts"),
        "{why:?}"
    );
    assert!(f.merge_puts().is_empty());
}

#[tokio::test]
async fn updates_off_leaves_a_behind_pr_to_the_owner() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.auto_merge("all").await;
    f.set("delivery.update_branch", json!("off")).await;
    f.mergeable();
    f.open_pr(HEAD, vec![gql_merge(bot_review(), "BEHIND", None)]);
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.mutations(UPDATE).is_empty());
    let why = f.blockers(&t).await.unwrap();
    assert!(why[0].contains("delivery.update_branch"), "{why:?}");
}

#[tokio::test]
async fn a_merge_token_refusal_is_recorded_once_and_stops_the_head() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.auto_merge("all").await;
    f.mergeable();
    f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/12/merge-async",
        vec![StubResponse::json(
            403,
            json!({ "message": "Resource not accessible by personal access token" }),
        )],
    );
    f.open_pr(HEAD, vec![gql_merge(bot_review(), "CLEAN", None)]);
    for _ in 0..4 {
        f.cycle().await;
    }
    assert_eq!(f.merge_puts().len(), 1, "one attempt on the head");
    let why = f.blockers(&t).await.unwrap();
    assert_eq!(why.len(), 1, "{why:?}");
    assert!(
        why[0].starts_with("Axle's merge token can't merge here: GitHub answered 403"),
        "{why:?}"
    );
    assert_eq!(
        f.count(&t, "PR #12: Axle's merge token can't merge here")
            .await,
        1
    );
    let row = f.row(&t).await;
    assert_eq!(row.denied_head.as_deref(), Some(HEAD));
}

/// GraphQL's review state of PR #12 at `head`, `BLOCKED` by its required checks, in a
/// repository that allows auto-merge: `gate` the base's classic rule requires `axle/gate`,
/// `armed` GitHub's auto-merge is on.
fn gql_native(head: &str, reviews: Value, gate: bool, armed: bool) -> StubResponse {
    let contexts: Vec<&str> = if gate {
        vec!["test", "axle/gate"]
    } else {
        vec!["test"]
    };
    StubResponse::ok(json!({ "data": { "repository": {
        "mergeCommitAllowed": true, "squashMergeAllowed": false, "rebaseMergeAllowed": false,
        "autoMergeAllowed": true, "viewerDefaultMergeMethod": "MERGE",
        "pullRequest": {
            "id": "PR_node12",
            "state": "OPEN", "isDraft": false, "headRefOid": head, "baseRefOid": "0123abcd",
            "mergeable": "MERGEABLE", "mergeStateStatus": "BLOCKED",
            "reviewDecision": null, "isMergeQueueEnabled": false,
            "title": "docs: explain auto-merge", "additions": 3, "deletions": 1,
            "author": { "__typename": "User", "login": "agent" },
            "autoMergeRequest": if armed { json!({ "enabledAt": "2026-11-28T10:00:00Z" }) }
                                else { Value::Null },
            "baseRef": { "branchProtectionRule": { "requiredStatusCheckContexts": contexts } },
            "files": { "totalCount": 1, "nodes": [{ "path": "docs/delivery.md" }] },
            "commits": { "nodes": [
                { "commit": { "author": { "user": { "login": "agent" } },
                              "committer": { "user": { "login": "agent" } } } }
            ]},
            "reviews": { "nodes": reviews },
            "comments": { "nodes": [] },
            "reviewThreads": { "totalCount": 0, "pageInfo": { "hasNextPage": false },
                               "nodes": [] }
        }
    }}}))
}

const DISABLE: &str = "disablePullRequestAutoMerge";
const NEXT: &str = "bb22cc33dd44ee55";

impl Fx {
    /// Native auto-merge on, GitHub answering the auto-merge mutations and statuses.
    async fn native(&self) {
        self.auto_merge("all").await;
        self.set("delivery.native_auto_merge", json!("auto")).await;
        self.mergeable();
        self.mutation_answers(
            NATIVE,
            StubResponse::ok(json!({ "data": { "enablePullRequestAutoMerge": {
                "pullRequest": { "autoMergeRequest": { "enabledAt": "2026-11-28T10:00:00Z" } }
            } } })),
        );
        self.mutation_answers(
            DISABLE,
            StubResponse::ok(json!({ "data": { "disablePullRequestAutoMerge": {
                "pullRequest": { "id": "PR_node12" } } } })),
        );
        for sha in [HEAD, NEXT] {
            self.stub.on(
                "POST",
                &format!("/repos/acme/web/statuses/{sha}"),
                vec![StubResponse::json(201, json!({ "id": 1 }))],
            );
        }
    }

    /// PR #12 open at `sha` with a required check still running.
    fn running(&self, sha: &str, review: StubResponse) {
        self.open_pr(sha, vec![review]);
        self.stub.get(
            &format!("/repos/acme/web/commits/{sha}/check-runs?per_page=100"),
            vec![StubResponse::ok(json!({ "check_runs": [
                { "name": "test", "status": "in_progress", "conclusion": null }
            ]}))],
        );
    }

    /// The `axle/gate` statuses Axle posted, as `(sha, state)`, oldest first.
    fn gate_statuses(&self) -> Vec<(String, String)> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path_and_query.contains("/statuses/"))
            .map(|r| {
                let body: Value = serde_json::from_str(&r.body).unwrap();
                assert_eq!(body["context"], "axle/gate");
                (
                    r.path_and_query.rsplit('/').next().unwrap().to_string(),
                    body["state"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn native_auto_merge_waits_on_required_checks_once_per_head() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.native().await;
    f.running(HEAD, gql_native(HEAD, bot_review(), true, false));
    for _ in 0..4 {
        f.cycle().await;
    }
    let sent = f.mutations(NATIVE);
    assert_eq!(sent.len(), 1, "{:?}", f.blockers(&t).await);
    assert_eq!(sent[0]["variables"]["method"], "MERGE");
    assert_eq!(sent[0]["variables"]["head"], HEAD);
    // `axle/gate` success on that head, before it was armed.
    assert_eq!(
        f.gate_statuses().first(),
        Some(&(HEAD.to_string(), "success".to_string()))
    );
    assert!(f.merge_puts().is_empty(), "GitHub merges it, not Axle");
    assert_eq!(f.count(&t, "PR #12: GitHub's auto-merge is on").await, 1);
    let why = f.blockers(&t).await.unwrap();
    assert!(
        why.iter()
            .any(|w| w.starts_with("GitHub's auto-merge is on")),
        "{why:?}"
    );
}

#[tokio::test]
async fn native_auto_merge_is_never_armed_without_a_required_gate_check() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.native().await;
    // Neither the classic rule nor the rulesets (unscripted: unknown) require `axle/gate`.
    f.running(HEAD, gql_native(HEAD, bot_review(), false, false));
    for _ in 0..4 {
        f.cycle().await;
    }
    assert!(f.mutations(NATIVE).is_empty());
    let why = f.blockers(&t).await.unwrap();
    assert!(
        why.iter()
            .any(|w| w.starts_with("GitHub's auto-merge needs `axle/gate`")),
        "{why:?}"
    );
    // The rulesets saying so is enough.
    f.stub.get(
        "/repos/acme/web/rules/branches/main",
        vec![StubResponse::ok(json!([{ "type": "required_status_checks",
            "parameters": { "required_status_checks": [{ "context": "axle/gate" }] } }]))],
    );
    f.clock.advance(time::Duration::minutes(30));
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.mutations(NATIVE).len(), 1, "{:?}", f.blockers(&t).await);
}

#[tokio::test]
async fn classic_protection_alone_can_require_the_gate_check() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.native().await;
    // The read cannot see the rule, and no ruleset (unscripted) requires `axle/gate`.
    f.running(HEAD, gql_native(HEAD, bot_review(), false, false));
    f.stub.get(
        "/repos/acme/web/branches/main/protection/required_status_checks",
        vec![StubResponse::json(
            403,
            json!({ "message": "Must have admin rights" }),
        )],
    );
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.mutations(NATIVE).is_empty(), "403 does not confirm it");
    // Classic protection says so: armed.
    f.stub.get(
        "/repos/acme/web/branches/main/protection/required_status_checks",
        vec![StubResponse::ok(
            json!({ "strict": false, "contexts": ["test"],
            "checks": [{ "context": "axle/gate", "app_id": null }] }),
        )],
    );
    f.clock.advance(time::Duration::minutes(30));
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.mutations(NATIVE).len(), 1, "{:?}", f.blockers(&t).await);
}

#[tokio::test]
async fn a_new_head_turns_native_auto_merge_off_and_fails_the_gate() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.native().await;
    f.running(HEAD, gql_native(HEAD, bot_review(), true, false));
    f.stub.get(
        FILES,
        vec![StubResponse::ok(file(
            "@@ -1,2 +1,2 @@ fn a()\n ctx\n-old\n+new",
        ))],
    );
    for _ in 0..4 {
        f.cycle().await;
    }
    assert_eq!(f.mutations(NATIVE).len(), 1);
    // A writer pushes another change: GitHub keeps its auto-merge on, and the review on the
    // old head does not carry over.
    f.running(NEXT, gql_native(NEXT, bot_review(), true, true));
    f.stub.get(
        FILES,
        vec![StubResponse::ok(file(
            "@@ -1,2 +1,2 @@ fn a()\n ctx\n-old\n+unchecked",
        ))],
    );
    for _ in 0..4 {
        f.cycle().await;
    }
    let off = f.mutations(DISABLE);
    assert_eq!(off.len(), 1, "{:?}", f.blockers(&t).await);
    assert_eq!(off[0]["variables"]["id"], "PR_node12");
    assert!(
        f.gate_statuses()
            .contains(&(NEXT.to_string(), "failure".to_string())),
        "{:?}",
        f.gate_statuses()
    );
    assert!(
        !f.gate_statuses()
            .contains(&(NEXT.to_string(), "success".to_string()))
    );
    assert_eq!(
        f.count(&t, "PR #12: GitHub's auto-merge turned off").await,
        1
    );
    let row = f.row(&t).await;
    assert!(row.native_error.unwrap().starts_with("turned off"));
    assert!(f.merge_puts().is_empty());
    assert_eq!(
        f.mutations(NATIVE).len(),
        1,
        "never armed on the unchecked head"
    );
}

#[tokio::test]
async fn a_paused_pr_is_never_auto_merged() {
    let f = stages_fx().await;
    let t = f.delivering().await;
    f.auto_merge("all").await;
    f.mergeable();
    f.open_pr(HEAD, vec![gql_merge(bot_review(), "CLEAN", None)]);
    assert!(f.store.set_auto_merge_paused(t.id, 12, true).await.unwrap());
    for _ in 0..3 {
        f.cycle().await;
    }
    assert!(f.merge_puts().is_empty());
    let why = f.blockers(&t).await.unwrap();
    assert_eq!(why.len(), 1, "{why:?}");
    assert!(why[0].starts_with("Auto-merge is paused"), "{why:?}");
    // Resumed: merged on the next check.
    assert!(
        f.store
            .set_auto_merge_paused(t.id, 12, false)
            .await
            .unwrap()
    );
    f.clock.advance(time::Duration::minutes(30));
    for _ in 0..3 {
        f.cycle().await;
    }
    assert_eq!(f.merge_puts().len(), 1);
}
