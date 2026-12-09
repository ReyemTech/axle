//! A task with several PRs (a stack) against the scripted GitHub stub: the poller follows
//! every PR, wakes and notes name the PR with its place ("PR #109 (5 of 5)"), auto-complete
//! waits for the whole stack, the Merged stage follows the last merge, a branch match adds
//! an unreported PR to the stack, and the cycle stays under its cap with five PRs.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::delivery::github::poller::{LogSink, Poller};
use axle::domain::{
    CiState, DeliveryStage, MessageKind, PrLinkedBy, PrState, Project, SessionId, Task, TaskStatus,
    WakeTrigger, short_id,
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
/// The incident's stack: #97 → #99 → #103 → #106 → #109.
const STACK: [i64; 5] = [97, 99, 103, 106, 109];

fn url(n: i64) -> String {
    format!("https://github.com/acme/web/pull/{n}")
}

/// The head commit of PR `n` (`v` tells versions apart).
fn sha(n: i64, v: u32) -> String {
    format!("{n:04x}{v:04x}aabbccdd")
}

/// PR `n` of a chain: based on `base`, head branch `feat/s{n}`.
#[derive(Clone)]
struct Pr {
    n: i64,
    base: String,
    head: String,
    sha: String,
    /// `None`: open; `Some(false)`: closed unmerged; `Some(true)`: merged.
    merged: Option<bool>,
    merge_sha: String,
}

impl Pr {
    fn json(&self) -> Value {
        json!({
            "number": self.n,
            "state": if self.merged.is_some() { "closed" } else { "open" },
            "title": format!("Change {}", self.n),
            "html_url": url(self.n),
            "merged_at": (self.merged == Some(true)).then_some("2026-11-28T09:55:00Z"),
            "merge_commit_sha": (self.merged == Some(true)).then_some(self.merge_sha.clone()),
            "head": { "ref": self.head, "sha": self.sha },
            "base": { "ref": self.base, "repo": { "default_branch": "main" } },
            "user": { "login": "agent-bot" },
            "mergeable": true,
            "mergeable_state": "clean",
        })
    }
}

/// The chain of `numbers`, each based on the one before (the first on `main`).
fn chain(numbers: &[i64]) -> Vec<Pr> {
    let mut base = "main".to_string();
    numbers
        .iter()
        .map(|&n| {
            let head = format!("feat/s{n}");
            let pr = Pr {
                n,
                base: base.clone(),
                head: head.clone(),
                sha: sha(n, 1),
                merged: None,
                merge_sha: format!("{n:04x}ffff0000merge"),
            };
            base = head;
            pr
        })
        .collect()
}

fn codex_review(sha: &str) -> Value {
    json!([{ "state": "COMMENTED", "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
             "commit": { "oid": sha } }])
}

fn thread(resolved: bool, at: &str) -> Value {
    json!({ "isResolved": resolved, "isOutdated": false,
            "comments": { "nodes": [{ "createdAt": at }] } })
}

/// GraphQL's review state of a PR at `head`.
fn gql(head: &str, threads: Value) -> StubResponse {
    let n = threads.as_array().map_or(0, Vec::len);
    StubResponse::ok(json!({ "data": { "repository": { "pullRequest": {
        "state": "OPEN", "isDraft": false, "headRefOid": head,
        "author": { "login": "agent-bot" },
        "reviews": { "nodes": codex_review(head) },
        "comments": { "nodes": [] },
        "reviewThreads": { "totalCount": n, "pageInfo": { "hasNextPage": false }, "nodes": threads }
    }}}}))
}

fn clean(head: &str) -> StubResponse {
    gql(head, json!([thread(true, "2026-11-28T09:30:00Z")]))
}

fn unresolved(head: &str, at: &str) -> StubResponse {
    gql(head, json!([thread(false, at)]))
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

async fn fx() -> Fx {
    fx_with(&[]).await
}

async fn fx_with(env: &[(&str, &str)]) -> Fx {
    let stub = GithubStub::start().await;
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let url = stub.url.clone();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_GITHUB_TOKEN" => Some("t0k".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        k => env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()),
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("t0k".into())))),
        store.clone(),
        clock.clone(),
    );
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
                    title: "stacked work".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, t.id).await.unwrap();
        t
    }

    /// A claimed task with every PR of `prs` reported, in order.
    async fn stacked(&self, prs: &[Pr]) -> Task {
        let t = self.claimed().await;
        for p in prs {
            self.state
                .delivery
                .link_pr(Caller::Agent(&self.owner), t.id, &url(p.n))
                .await
                .unwrap();
        }
        t
    }

    /// `stacked`, then completed by its agent into `delivering`.
    async fn delivering(&self, prs: &[Pr]) -> Task {
        let t = self.stacked(prs).await;
        let done = self
            .state
            .tasks
            .complete(
                &self.owner,
                t.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Delivering);
        done
    }

    /// GitHub's view of `prs`: the list, each PR, green CI on each head, no REST reviews,
    /// and each PR's GraphQL answer (`review`, by PR number).
    fn github(&self, prs: &[Pr], review: &dyn Fn(&Pr) -> Vec<StubResponse>) {
        self.stub.get(
            LIST,
            vec![StubResponse::ok(json!(
                prs.iter().map(Pr::json).collect::<Vec<_>>()
            ))],
        );
        for p in prs {
            self.pr(p);
            self.ci(p, "success");
            self.stub.on_body(
                "POST",
                "/graphql",
                &format!("\"number\":{}", p.n),
                review(p),
            );
        }
    }

    fn pr(&self, p: &Pr) {
        let n = p.n;
        self.stub.get(
            &format!("/repos/acme/web/pulls/{n}"),
            vec![StubResponse::ok(p.json())],
        );
        for path in [
            format!("/repos/acme/web/pulls/{n}/reviews?per_page=100"),
            format!("/repos/acme/web/pulls/{n}/comments?sort=created&direction=desc&per_page=100"),
            format!("/repos/acme/web/issues/{n}/comments?per_page=100"),
            format!("/repos/acme/web/pulls/{n}/files?per_page=100"),
        ] {
            self.stub.get(&path, vec![StubResponse::ok(json!([]))]);
        }
    }

    fn ci(&self, p: &Pr, conclusion: &str) {
        self.stub.get(
            &format!("/repos/acme/web/commits/{}/check-runs?per_page=100", p.sha),
            vec![StubResponse::ok(json!({ "check_runs": [
                { "name": "test", "status": "completed", "conclusion": conclusion }
            ]}))],
        );
        self.stub.get(
            &format!("/repos/acme/web/commits/{}/status?per_page=100", p.sha),
            vec![StubResponse::ok(
                json!({ "state": "pending", "statuses": [] }),
            )],
        );
    }

    async fn cycle(&self) {
        self.poller.cycle().await;
        self.clock.advance(time::Duration::minutes(2));
    }

    async fn cycles(&self, n: usize) {
        for _ in 0..n {
            self.cycle().await;
        }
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

    /// Makes the owner's session wakeable: heartbeating and idle for the last 10 s.
    async fn idle_owner(&self) {
        let now = self.clock.now();
        self.store
            .report_turn(
                self.owner.session.id,
                Some(axle::domain::TurnState::Idle),
                Some(axle::domain::WakeChannel::ClaudeSocket),
                now - time::Duration::seconds(10),
            )
            .await
            .unwrap();
        self.store
            .touch_heartbeat(self.owner.session.id, now)
            .await
            .unwrap();
    }

    async fn wakes(&self, trigger: WakeTrigger) -> u32 {
        self.store
            .count_wake_attempts(&axle::store::AttemptQuery {
                kind: axle::domain::WakeKind::Wake,
                outcome: axle::domain::WakeOutcome::Sent,
                session: Some(self.owner.session.id),
                task: None,
                from_agent: None,
                triggers: Some(vec![trigger]),
                since: T0 - time::Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }
}

const CLEAN: &str = "Auto-completed: review clean, CI green";
const MERGED: &str = "Auto-completed: PR merged";

/// The incident: PR 1 clean and green while PR 2 still has an unresolved thread. The task
/// stays claimed; once PR 2 is clean too, it completes.
#[tokio::test]
async fn stack_pr1_clean_pr2_open_stays_claimed() {
    let f = fx().await;
    let prs = chain(&[97, 99]);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| {
        if p.n == 97 {
            vec![clean(&p.sha)]
        } else {
            vec![unresolved(&p.sha, "2026-11-28T09:40:00Z")]
        }
    });
    f.cycles(4).await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
    assert_eq!(f.count(&t, CLEAN).await, 0);
    // Both PRs were followed: each head's CI was read.
    let prs_now = f.store.task_prs(&[t.id]).await.unwrap();
    assert!(
        prs_now.iter().all(|p| p.ci_state == CiState::Passing),
        "{prs_now:?}"
    );

    // PR 2's thread is resolved: the whole stack is clean.
    f.stub.on_body(
        "POST",
        "/graphql",
        "\"number\":99",
        vec![clean(&prs[1].sha)],
    );
    f.cycle().await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Delivering);
    assert_eq!(f.count(&t, CLEAN).await, 1);
    let done = f
        .store
        .task_events(t.id)
        .await
        .unwrap()
        .into_iter()
        .rev()
        .find(|e| e.kind == axle::domain::TaskEventKind::Done)
        .unwrap();
    let payload = done.payload.unwrap();
    assert_eq!(payload["links"], json!([url(97), url(99)]));
    assert_eq!(payload["prs"], json!([97, 99]));
}

#[tokio::test]
async fn stack_all_clean_completes() {
    let f = fx().await;
    let prs = chain(&STACK);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.cycles(3).await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
    assert_eq!(f.count(&t, CLEAN).await, 1);
}

#[tokio::test]
async fn closed_superseded_pr_does_not_block() {
    let f = fx().await;
    let mut prs = chain(&[97, 99]);
    // #97 was closed unmerged and replaced by #99 (based on main).
    prs[0].merged = Some(false);
    prs[1].base = "main".into();
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.cycles(3).await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
}

/// PR 1 merging into main records nothing while PR 2 is open; the last merge records
/// Merged with its own merge commit, and completes a claimed task.
#[tokio::test]
async fn stack_last_merge_records_merged_with_its_sha() {
    let f = fx().await;
    let mut prs = chain(&[97, 99]);
    let t = f.stacked(&prs).await;
    // Nothing clean: only the merges move the task.
    f.github(&prs, &|p| vec![unresolved(&p.sha, "2026-11-28T09:40:00Z")]);
    f.cycles(2).await;

    prs[0].merged = Some(true);
    // GitHub retargets #99 onto main once its parent merged.
    prs[1].base = "main".into();
    f.github(&prs, &|p| vec![unresolved(&p.sha, "2026-11-28T09:40:00Z")]);
    f.cycles(2).await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Claimed, "PR 2 is still open");
    assert_eq!(now.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(f.count(&t, MERGED).await, 0);

    prs[1].merged = Some(true);
    f.github(&prs, &|p| vec![unresolved(&p.sha, "2026-11-28T09:40:00Z")]);
    f.cycles(2).await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Delivering);
    assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(f.count(&t, MERGED).await, 1);
    let signals = f.store.recent_signals(f.project.id, 10).await.unwrap();
    let merged: Vec<_> = signals
        .iter()
        .filter(|s| s.kind == axle::domain::SignalKind::Merged)
        .collect();
    assert_eq!(merged.len(), 1, "{signals:?}");
    assert_eq!(merged[0].sha.as_deref(), Some(prs[1].merge_sha.as_str()));
}

/// A review finding on the top PR of a five-PR stack: the owner is woken, and the note
/// names the PR with its place.
#[tokio::test]
async fn finding_on_pr5_wakes_owner_and_names_it() {
    let f = fx().await;
    f.auto_complete(false).await;
    let prs = chain(&STACK);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.idle_owner().await;
    f.cycle().await;
    let finding = json!([{ "id": 5, "user": {"login": "chatgpt-codex-connector[bot]"},
        "body": "![P2 Badge](https://img.shields.io/badge/P2-yellow) Handle the error",
        "path": "src/a.rs", "line": 3 }]);
    f.stub.get(
        "/repos/acme/web/pulls/109/comments?sort=created&direction=desc&per_page=100",
        vec![StubResponse::ok(finding)],
    );
    f.clock.advance(time::Duration::minutes(10));
    f.idle_owner().await;
    f.cycle().await;
    assert_eq!(
        f.count(&t, "New review comments on PR #109 (5 of 5)").await,
        1,
        "{:?}",
        f.subjects(&t).await
    );
    assert_eq!(f.wakes(WakeTrigger::ReviewActivity).await, 1);
    let findings = f.store.review_findings(t.id).await.unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].number, 109);
}

/// A delivering task whose third PR gets a new unresolved thread goes back to claimed.
#[tokio::test]
async fn finding_on_pr3_reopens_delivering_task() {
    let f = fx().await;
    let prs = chain(&[97, 99, 103]);
    let t = f.delivering(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.cycles(2).await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
    // A review after the completion on #103 only; it moves that PR's review cursor.
    f.stub.on_body(
        "POST",
        "/graphql",
        "\"number\":103",
        vec![unresolved(&prs[2].sha, "2026-11-28T11:00:00Z")],
    );
    f.stub.get(
        "/repos/acme/web/pulls/103/reviews?per_page=100",
        vec![StubResponse::ok(json!([
            { "id": 77, "user": {"login": "carol"}, "state": "COMMENTED", "body": "" }
        ]))],
    );
    f.cycles(2).await;
    let now = f.task(&t).await;
    assert_eq!(now.status, TaskStatus::Claimed);
    assert_eq!(
        f.count(
            &t,
            "Back to claimed: new review findings on PR #103 (3 of 3)"
        )
        .await,
        1,
        "{:?}",
        f.subjects(&t).await
    );
}

/// CI failing on a child PR: one note naming it, one wake, however often it is read.
#[tokio::test]
async fn ci_failing_on_child_wakes_once_per_head() {
    let f = fx().await;
    f.auto_complete(false).await;
    let prs = chain(&[97, 99]);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.ci(&prs[1], "failure");
    for _ in 0..4 {
        f.idle_owner().await;
        f.cycle().await;
        f.clock.advance(time::Duration::minutes(10));
    }
    assert_eq!(f.count(&t, "CI failing on PR #99 (2 of 2)").await, 1);
    assert_eq!(f.count(&t, "CI failing on PR #97 (1 of 2)").await, 0);
    assert_eq!(f.wakes(WakeTrigger::CiFailing).await, 1);
    let prs_now = f.store.task_prs(&[t.id]).await.unwrap();
    let ci: Vec<_> = prs_now.iter().map(|p| (p.number, p.ci_state)).collect();
    assert_eq!(
        ci,
        [(Some(97), CiState::Passing), (Some(99), CiState::Failing)]
    );
}

/// An open PR whose head branch carries the task's short id is added to the stack of a
/// task that already holds a PR.
#[tokio::test]
async fn branch_short_id_adds_second_pr() {
    let f = fx().await;
    f.auto_complete(false).await;
    let mut prs = chain(&[97, 99]);
    let t = f.stacked(&prs[..1]).await;
    prs[1].head = format!("feat/{}-part-2", short_id(t.id));
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.cycles(2).await;
    let linked = f.store.task_prs(&[t.id]).await.unwrap();
    let got: Vec<_> = linked
        .iter()
        .map(|p| (p.number, p.linked_by, p.position, p.of))
        .collect();
    assert_eq!(
        got,
        [
            (Some(97), PrLinkedBy::Agent, 1, 2),
            (Some(99), PrLinkedBy::BranchMatch, 2, 2)
        ]
    );
}

/// A title that mentions the short id is a reference, not ownership: it never adds to a
/// task that already holds a PR.
#[tokio::test]
async fn title_match_does_not_add_to_linked_task() {
    let f = fx().await;
    f.auto_complete(false).await;
    let prs = chain(&[97, 99]);
    let t = f.stacked(&prs[..1]).await;
    let mut other = prs[1].json();
    other["title"] = json!(format!("Follow-up to {}", short_id(t.id)));
    f.stub
        .get(LIST, vec![StubResponse::ok(json!([prs[0].json(), other]))]);
    f.pr(&prs[0]);
    f.ci(&prs[0], "success");
    f.cycles(2).await;
    let linked = f.store.task_prs(&[t.id]).await.unwrap();
    assert_eq!(
        linked.iter().map(|p| p.number).collect::<Vec<_>>(),
        [Some(97)]
    );
}

/// Five PRs cost five times one PR's reads: the cycle stays under its cap, and every PR is
/// still read within a few cycles.
#[tokio::test]
async fn budget_caps_requests_with_five_prs() {
    let f = fx_with(&[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "10")]).await;
    f.auto_complete(false).await;
    let prs = chain(&STACK);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    for _ in 0..8 {
        f.stub.clear();
        let report = f.poller.cycle().await;
        let sent = f.stub.requests().len() as u32;
        assert_eq!(report.requests, sent, "every request is counted");
        assert!(sent <= 10, "{sent} requests over a cap of 10");
        f.clock.advance(time::Duration::minutes(2));
    }
    let linked = f.store.task_prs(&[t.id]).await.unwrap();
    assert!(
        linked
            .iter()
            .all(|p| p.ci_state == CiState::Passing && p.head_sha.is_some()),
        "every PR read: {:?}",
        linked
            .iter()
            .map(|p| (p.number, p.ci_state))
            .collect::<Vec<_>>()
    );
}

/// PR 1 merged while PR 2 was open; PR 2 is then closed unmerged (superseded): the stack is
/// done, and Merged is recorded with PR 1's merge commit.
#[tokio::test]
async fn closing_the_last_open_pr_records_the_earlier_merge() {
    let f = fx().await;
    let mut prs = chain(&[97, 99]);
    let t = f.stacked(&prs).await;
    prs[0].merged = Some(true);
    prs[1].base = "main".into();
    f.github(&prs, &|p| vec![unresolved(&p.sha, "2026-11-28T09:40:00Z")]);
    f.cycles(2).await;
    assert_eq!(f.task(&t).await.delivery_stage, Some(DeliveryStage::InPr));

    prs[1].merged = Some(false);
    f.github(&prs, &|p| vec![unresolved(&p.sha, "2026-11-28T09:40:00Z")]);
    f.cycles(2).await;
    let now = f.task(&t).await;
    assert_eq!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(now.status, TaskStatus::Delivering);
    let signals = f.store.recent_signals(f.project.id, 10).await.unwrap();
    let merged: Vec<_> = signals
        .iter()
        .filter(|s| s.kind == axle::domain::SignalKind::Merged)
        .collect();
    assert_eq!(merged.len(), 1, "{signals:?}");
    assert_eq!(merged[0].sha.as_deref(), Some(prs[0].merge_sha.as_str()));
}

/// More open PRs than one cycle can read: each cycle reads the review state of only some of
/// them, and the others count with their last read while nothing moved, so a clean stack
/// still completes over several cycles, within the cap.
#[tokio::test]
async fn stack_verdict_completes_across_capped_cycles() {
    let f = fx_with(&[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "3")]).await;
    let prs = chain(&[97, 98, 99]);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    for _ in 0..30 {
        f.stub.clear();
        let report = f.poller.cycle().await;
        assert!(
            report.requests <= 3,
            "{} requests over a cap of 3",
            report.requests
        );
        f.clock.advance(time::Duration::minutes(2));
        if f.task(&t).await.status == TaskStatus::Delivering {
            break;
        }
    }
    assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
    assert_eq!(f.count(&t, CLEAN).await, 1);
}

/// Each open PR of a stack reserves its own changed files; the bottom PR merging ends only
/// its own reservations, and the top PR keeps every one of its files.
#[tokio::test]
async fn merging_the_bottom_pr_keeps_the_top_prs_reservations() {
    let f = fx().await;
    f.auto_complete(false).await;
    let mut prs = chain(&[97, 99]);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    for (n, file) in [(97, "src/a.rs"), (99, "src/b.rs")] {
        f.stub.get(
            &format!("/repos/acme/web/pulls/{n}/files?per_page=100"),
            vec![StubResponse::ok(json!([
                { "filename": file, "status": "modified" },
                { "filename": "src/shared.rs", "status": "modified" },
            ]))],
        );
    }
    let live = || async {
        f.store
            .live_reservations(Some(f.project.id), f.clock.now())
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.task.id == t.id)
            .map(|r| (r.pr, r.paths))
            .collect::<Vec<_>>()
    };
    f.cycles(3).await;
    let both = live().await;
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both.contains(&(Some(97), vec!["src/a.rs".into(), "src/shared.rs".into()])));
    assert!(both.contains(&(Some(99), vec!["src/b.rs".into(), "src/shared.rs".into()])));

    prs[0].merged = Some(true);
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.cycles(3).await;
    assert_eq!(
        live().await,
        vec![(
            Some(99),
            vec!["src/b.rs".to_string(), "src/shared.rs".to_string()]
        )]
    );
}

/// The reported bottom PR is read merged in the same list that first shows an unreported
/// open PR on the task's branch: the open PR is added before the merge is applied, so the
/// task is not finished without it.
#[tokio::test]
async fn an_unreported_stack_pr_is_linked_before_the_bottom_merge_applies() {
    let f = fx().await;
    let mut prs = chain(&[97, 99]);
    let t = f.delivering(&prs[..1]).await;
    // The bottom PR is followed while open, before the other PR exists.
    f.github(&prs[..1], &|p| vec![clean(&p.sha)]);
    f.cycles(2).await;
    assert_eq!(
        f.store
            .task_pr(t.id)
            .await
            .unwrap()
            .unwrap()
            .head_sha
            .as_deref(),
        Some(prs[0].sha.as_str())
    );
    prs[0].merged = Some(true);
    prs[1].head = format!("feat/{}-part-2", short_id(t.id));
    f.github(&prs, &|p| vec![clean(&p.sha)]);
    f.cycle().await;
    let linked = f.store.task_prs(&[t.id]).await.unwrap();
    assert_eq!(
        linked.iter().map(|p| p.number).collect::<Vec<_>>(),
        [Some(97), Some(99)]
    );
    let now = f.task(&t).await;
    assert_ne!(now.delivery_stage, Some(DeliveryStage::Merged));
    assert_eq!(now.status, TaskStatus::Delivering);
}

/// A same-list fallback link is visible to merged-parent retargeting before the parent
/// lifecycle is applied. The child must be fetched and moved to the parent's base first.
#[tokio::test]
async fn newly_fallback_linked_child_is_retargeted_before_parent_merge_applies() {
    let f = fx().await;
    let mut prs = chain(&[97]);
    let parent_task = f.delivering(&prs).await;
    let existing_child_pr = chain(&[98]).remove(0);
    let child_task = f.delivering(std::slice::from_ref(&existing_child_pr)).await;
    let mut initial = prs.clone();
    initial.push(existing_child_pr.clone());
    f.github(&initial, &|p| vec![clean(&p.sha)]);
    f.cycles(2).await;

    prs[0].merged = Some(true);
    let mut child = chain(&[99]).remove(0);
    child.base = prs[0].head.clone();
    child.head = format!("feat/{}-part-2", short_id(child_task.id));
    let pulls = vec![prs[0].clone(), existing_child_pr.clone(), child.clone()];
    f.github(&pulls, &|p| vec![clean(&p.sha)]);
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/99",
        vec![StubResponse::ok(json!({ "base": "main" }))],
    );
    f.stub.clear();
    f.cycle().await;

    let child_snapshot = f
        .store
        .task_prs(&[child_task.id])
        .await
        .unwrap()
        .into_iter()
        .find(|pr| pr.number == Some(99))
        .expect("fallback linking must discover the child in this list response");
    let requests = f.stub.requests();
    assert!(
        requests.iter().any(|request| {
            request.method == "GET" && request.path_and_query == "/repos/acme/web/pulls/99"
        }),
        "same-list child must be fetched before applying the merged parent: {requests:?}"
    );
    assert!(
        requests.iter().any(|request| {
            request.method == "PATCH" && request.path_and_query == "/repos/acme/web/pulls/99"
        }),
        "same-list child must be retargeted before applying the merged parent: {requests:?}"
    );
    assert_eq!(child_snapshot.number, Some(99));
    assert_eq!(child_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(child_snapshot.stacked_on, None);
    let parent_snapshot = f
        .store
        .task_prs(&[parent_task.id])
        .await
        .unwrap()
        .into_iter()
        .find(|pr| pr.number == Some(97))
        .unwrap();
    assert_eq!(parent_snapshot.state, PrState::Merged);
    let parent = f.task(&parent_task).await;
    assert_eq!(parent.delivery_stage, Some(DeliveryStage::Merged));
    let child = f.task(&child_task).await;
    assert_eq!(child.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(child.status, TaskStatus::Delivering);
    assert!(
        f.subjects(&child_task)
            .await
            .iter()
            .any(|subject| subject.contains("retarget")),
        "retarget notice must be durable with the linked child"
    );
}

/// An already-linked child can have no stored base ref yet. Use its current list base to
/// discover that it is stacked on the merged parent and retarget it in the same pass.
#[tokio::test]
async fn merged_parent_uses_list_base_for_child_with_empty_snapshot_base() {
    let f = fx().await;
    let mut parent_prs = chain(&[97]);
    let parent_task = f.delivering(&parent_prs).await;
    f.github(&parent_prs, &|p| vec![clean(&p.sha)]);
    f.cycle().await;

    parent_prs[0].merged = Some(true);
    let mut child_pr = chain(&[99]).remove(0);
    child_pr.base = parent_prs[0].head.clone();
    let child_task = f.delivering(std::slice::from_ref(&child_pr)).await;
    let before = f
        .store
        .task_prs(&[child_task.id])
        .await
        .unwrap()
        .into_iter()
        .find(|pr| pr.number == Some(99))
        .unwrap();
    assert_eq!(before.base_ref, None);

    let pulls = vec![parent_prs[0].clone(), child_pr.clone()];
    f.github(&pulls, &|p| vec![clean(&p.sha)]);
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/99",
        vec![StubResponse::ok(json!({ "base": "main" }))],
    );
    f.stub.clear();
    f.cycle().await;

    let requests = f.stub.requests();
    assert!(
        requests.iter().any(|request| {
            request.method == "GET" && request.path_and_query == "/repos/acme/web/pulls/99"
        }),
        "the linked child must be fetched from its current stack relationship: {requests:?}"
    );
    assert!(
        requests.iter().any(|request| {
            request.method == "PATCH" && request.path_and_query == "/repos/acme/web/pulls/99"
        }),
        "the linked child must be retargeted from its current stack relationship: {requests:?}"
    );
    let child_snapshot = f
        .store
        .task_prs(&[child_task.id])
        .await
        .unwrap()
        .into_iter()
        .find(|pr| pr.number == Some(99))
        .unwrap();
    assert_eq!(child_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(child_snapshot.stacked_on, None);
    assert_eq!(
        f.task(&parent_task).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
    assert_eq!(
        f.task(&child_task).await.delivery_stage,
        Some(DeliveryStage::InPr)
    );
    assert!(
        f.subjects(&child_task)
            .await
            .iter()
            .any(|subject| subject.contains("retarget")),
        "retarget notice must be durable"
    );
}

/// A later Pull read can have newer PR state than the retarget read. Preserve its snapshot
/// fields while carrying forward only the base updated by the earlier retarget.
#[tokio::test]
async fn later_pull_snapshot_keeps_newer_child_head_and_state_after_retarget() {
    let f = fx().await;
    let mut parent_prs = chain(&[97]);
    let parent_task = f.delivering(&parent_prs).await;
    f.github(&parent_prs, &|p| vec![clean(&p.sha)]);
    f.cycle().await;

    parent_prs[0].merged = Some(true);
    let mut child_pr = chain(&[99]).remove(0);
    child_pr.base = parent_prs[0].head.clone();
    let child_task = f.delivering(std::slice::from_ref(&child_pr)).await;
    let pulls = vec![parent_prs[0].clone(), child_pr.clone()];
    f.github(&pulls, &|p| vec![clean(&p.sha)]);

    let mut later_child = child_pr.clone();
    later_child.sha = sha(99, 2);
    later_child.merged = Some(false);
    f.stub.get(
        "/repos/acme/web/pulls/99",
        vec![
            StubResponse::ok(child_pr.json()),
            StubResponse::ok(later_child.json())
                .etag("\"child-v2\"")
                .conditional(),
        ],
    );
    f.stub.on(
        "PATCH",
        "/repos/acme/web/pulls/99",
        vec![StubResponse::ok(json!({ "base": "main" }))],
    );
    f.stub.clear();
    f.cycle().await;

    let child_snapshot = f
        .store
        .task_prs(&[child_task.id])
        .await
        .unwrap()
        .into_iter()
        .find(|pr| pr.number == Some(99))
        .unwrap();
    assert_eq!(
        child_snapshot.head_sha.as_deref(),
        Some(later_child.sha.as_str())
    );
    assert_eq!(child_snapshot.state, PrState::Closed);
    assert_eq!(child_snapshot.base_ref.as_deref(), Some("main"));
    assert_eq!(
        f.store
            .get_etag("GET /repos/acme/web/pulls/99")
            .await
            .unwrap()
            .as_deref(),
        Some("\"child-v2\"")
    );
    assert_eq!(
        f.task(&parent_task).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
}

/// GraphQL's review state of a PR at `head` that the auto-merge gate passes: a merge-only
/// repository, GitHub's merge state `CLEAN`, a GitHub App's review on the head, one doc.
fn gate_clean(head: &str) -> StubResponse {
    StubResponse::ok(json!({ "data": { "repository": {
        "mergeCommitAllowed": true, "squashMergeAllowed": false, "rebaseMergeAllowed": false,
        "autoMergeAllowed": false, "viewerDefaultMergeMethod": "MERGE",
        "pullRequest": {
            "state": "OPEN", "isDraft": false, "headRefOid": head, "baseRefOid": "00ff",
            "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "reviewDecision": null, "isMergeQueueEnabled": false,
            "title": "docs: explain the stack", "additions": 3, "deletions": 1,
            "author": { "__typename": "User", "login": "agent-bot" },
            "files": { "totalCount": 1, "nodes": [{ "path": "docs/stack.md" }] },
            "commits": { "nodes": [
                { "commit": { "author": { "user": { "login": "agent-bot" } },
                              "committer": { "user": { "login": "agent-bot" } } } }
            ]},
            "reviews": { "nodes": [
                { "state": "COMMENTED", "author": { "__typename": "Bot", "login": "coderabbitai" },
                  "commit": { "oid": head }, "comments": { "totalCount": 0 } }
            ]},
            "comments": { "nodes": [] },
            "reviewThreads": { "totalCount": 0, "pageInfo": { "hasNextPage": false },
                               "nodes": [] }
        }
    }}}))
}

/// The bottom PR's verdict, cached for auto-complete while PR 2 keeps the task claimed, is
/// never the auto-merge gate's input: with its fresh read failing, nothing merges.
#[tokio::test]
async fn a_cached_verdict_never_auto_merges() {
    let f = fx().await;
    let prs = chain(&[97, 99]);
    let t = f.stacked(&prs).await;
    f.github(&prs, &|p| {
        if p.n == 97 {
            vec![gate_clean(&p.sha)]
        } else {
            vec![unresolved(&p.sha, "2026-11-28T09:40:00Z")]
        }
    });
    f.stub.get(
        "/repos/acme/web",
        vec![StubResponse::ok(json!({
            "allow_merge_commit": true, "allow_squash_merge": false,
            "allow_rebase_merge": false
        }))],
    );
    f.stub.on(
        "PUT",
        "/repos/acme/web/pulls/97/merge-async",
        vec![StubResponse::ok(
            json!({ "status": "merged", "details": { "sha": "abc123" } }),
        )],
    );
    f.cycles(2).await;
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);

    // Auto-merge goes on, and the next read of PR 1 fails: only its cached verdict is left.
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(f.project.id),
        "delivery.auto_merge",
        &json!("all"),
    )
    .await
    .unwrap();
    f.stub.on_body(
        "POST",
        "/graphql",
        "\"number\":97",
        vec![StubResponse::status(422)],
    );
    f.cycle().await;
    let puts: Vec<_> = f
        .stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "PUT")
        .collect();
    assert!(
        puts.is_empty(),
        "nothing merges on a cached verdict: {puts:?}"
    );
    assert_eq!(f.task(&t).await.status, TaskStatus::Claimed);
}

#[path = "common/github_pr_stack_follow_task.rs"]
mod task_follow_tests;
