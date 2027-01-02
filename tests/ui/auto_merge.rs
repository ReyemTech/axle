//! Auto-merge on the task page: each PR's Pause auto-merge / Resume (the pause mark the rule
//! reads, and a dequeue for a queued PR), and the "Why this did not auto-merge" panel built
//! from the decisions the page already reads.

use super::*;
use crate::github_stub::{GithubStub, StubResponse};
use axle::clock::Clock;
use axle::delivery::engine::decide::auto_merge::{PAUSE_MARK_RULE, PAUSED, pause_marked};
use axle::settings::SettingScope;
use axle::store::{ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey};
use serde_json::json;

const REPO: &str = "acme/platform-infra";

/// An app whose GitHub API is `stub` (read and merge tokens set), signed in, with a task
/// linked to PR #12 (and `extra` more PRs) of `acme/platform-infra`.
async fn fx(stub: &GithubStub, mode: Option<&str>, extra: &[i64]) -> (App, String, Task) {
    let url = stub.url.clone();
    let app = app_with(move |c| {
        *c = ServerConfig::from_lookup(|k| match k {
            // These tests read the classic pages.
            "AXL_UI_REACT" => Some("off".into()),
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_TOKEN" => Some("r0k".into()),
            "AXL_GITHUB_MERGE_TOKEN" => Some("w0k".into()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Ship it", None).await;
    for n in std::iter::once(12).chain(extra.iter().copied()) {
        app.state
            .delivery
            .link_pr(
                Caller::Human,
                task.id,
                &format!("https://github.com/{REPO}/pull/{n}"),
            )
            .await
            .unwrap();
        app.state
            .store
            .update_pr_snapshot(
                &axle::store::PrSnapshot {
                    repo: REPO.into(),
                    number: n,
                    state: axle::domain::PrState::Open,
                    title: "Change".into(),
                    head_ref: format!("feat/{n}"),
                    head_sha: "aa1".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: Some("clean".into()),
                    opened_at: None,
                },
                app.clock.now(),
            )
            .await
            .unwrap();
    }
    if let Some(mode) = mode {
        axle::service::settings::set(
            &*app.state.store,
            app.clock.now(),
            SettingScope::Project(infra.agent.project_id.unwrap()),
            "delivery.auto_merge",
            &json!(mode),
        )
        .await
        .unwrap();
    }
    (app, cookie, task)
}

fn key(app: &App, number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: axle::delivery::engine::github::github_host(&app.state.config.github.api_url),
        repo_path: REPO.into(),
        number,
    }
}

async fn paused(app: &App) -> bool {
    pause_marked(&app.state.store.engine_marks(&key(app, 12)).await.unwrap())
}

async fn press(app: &App, cookie: &str, task: &Task, paused: bool) -> Page {
    let csrf = csrf_for(app, cookie).await;
    app.post_form(
        &format!("/ui/tasks/{}/auto-merge", task.id),
        Some(cookie),
        &form(
            &csrf,
            &[
                ("pr", "12"),
                ("repo", REPO),
                ("paused", if paused { "true" } else { "false" }),
            ],
        ),
    )
    .await
}

#[tokio::test]
async fn pause_writes_the_mark_and_resume_lifts_it() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[]).await;
    // GitHub's queue, read live: the PR is not in it.
    stub.on_body(
        "POST",
        "/graphql",
        "mergeQueueEntry",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
        }))],
    );
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#auto-merge-12 button"),
        ["Pause auto-merge"],
        "{}",
        page.body
    );

    let done = press(&app, &cookie, &task, true).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(
        done.location.as_deref(),
        Some(format!("/ui/tasks/{}#auto-merge", task.id).as_str())
    );
    assert!(paused(&app).await);
    let marks = app.state.store.engine_marks(&key(&app, 12)).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].rule, PAUSE_MARK_RULE);
    assert_eq!(marks[0].detail[PAUSED], json!(true));
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#auto-merge-12 button"),
        ["Auto-merge paused · Resume"]
    );
    assert_eq!(
        page.attrs("#auto-merge-12[data-paused]", "id"),
        ["auto-merge-12"]
    );
    // The task's thread says so; nothing was queued, so no dequeue was sent.
    assert!(page.text().contains("Auto-merge paused on PR #12"));
    assert!(
        !stub
            .requests()
            .iter()
            .any(|r| r.body.contains("dequeuePullRequest")),
        "not queued: nothing to dequeue"
    );

    let done = press(&app, &cookie, &task, false).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    assert!(!paused(&app).await, "resumed");
    let marks = app.state.store.engine_marks(&key(&app, 12)).await.unwrap();
    assert_eq!(marks.len(), 1, "one mark per PR, rewritten");
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#auto-merge-12 button"),
        ["Pause auto-merge"]
    );
}

#[tokio::test]
async fn pausing_a_queued_pr_takes_it_out_of_the_queue() {
    use axle::domain::PrQueue;
    use axle::store::PrQueueWrite;
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[]).await;
    app.state
        .store
        .set_pr_queue(&PrQueueWrite {
            task: task.id,
            repo: REPO.into(),
            number: 12,
            head_sha: "aa1".into(),
            queue: Some(PrQueue {
                state: "queued".into(),
                position: 1,
            }),
            observed_at: app.clock.now(),
        })
        .await
        .unwrap();
    stub.get(
        &format!("/repos/{REPO}/pulls/12"),
        vec![StubResponse::ok(json!({
            "number": 12, "state": "open", "title": "Change",
            "html_url": format!("https://github.com/{REPO}/pull/12"),
            "merged_at": null, "merge_commit_sha": null,
            // Pushed since Axle's row read `aa1`: the dequeue is recorded at GitHub's head.
            "head": { "ref": "feat/12", "sha": "bb2" },
            "base": { "ref": "main", "repo": { "default_branch": "main" } },
            "mergeable": true, "mergeable_state": "clean", "draft": false,
            "node_id": "PR_kwDO12",
        }))],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "mergeQueueEntry { state",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}}
        }))],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "dequeuePullRequest",
        vec![StubResponse::ok(json!({
            "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
        }))],
    );
    let done = press(&app, &cookie, &task, true).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(paused(&app).await);
    let dequeue = stub
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.body.contains("dequeuePullRequest"))
        .expect("a dequeue");
    assert_eq!(dequeue.authorization.as_deref(), Some("Bearer w0k"));
    let body: serde_json::Value = serde_json::from_str(&dequeue.body).unwrap();
    assert!(
        body["query"]
            .as_str()
            .unwrap()
            .contains("dequeuePullRequest")
    );
    assert_eq!(body["variables"], json!({ "id": "PR_kwDO12" }));
    let marks = app.state.store.engine_marks(&key(&app, 12)).await.unwrap();
    assert_eq!(marks[0].detail["dequeued_head"], json!("bb2"));
    assert!(marks[0].detail["dequeued_at"].is_string());
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        page.text()
            .contains("Auto-merge paused on PR #12 and taken out of the merge queue"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn a_second_pause_reads_the_queue_live_not_cached() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[]).await;
    stub.get(
        &format!("/repos/{REPO}/pulls/12"),
        vec![StubResponse::ok(json!({
            "number": 12, "state": "open", "title": "Change",
            "html_url": format!("https://github.com/{REPO}/pull/12"),
            "merged_at": null, "merge_commit_sha": null,
            "head": { "ref": "feat/12", "sha": "aa1" },
            "base": { "ref": "main", "repo": { "default_branch": "main" } },
            "mergeable": true, "mergeable_state": "clean", "draft": false,
            "node_id": "PR_kwDO12",
        }))],
    );
    // First read: not queued. Every read after it (auto-merge enqueued it after the resume,
    // seconds ago): queued.
    stub.on_body(
        "POST",
        "/graphql",
        "mergeQueueEntry { state",
        vec![
            StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
            })),
            StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}}
            })),
        ],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "dequeuePullRequest",
        vec![StubResponse::ok(json!({
            "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
        }))],
    );
    let dequeues = || {
        stub.requests()
            .iter()
            .filter(|r| r.body.contains("dequeuePullRequest"))
            .count()
    };
    press(&app, &cookie, &task, true).await;
    assert_eq!(dequeues(), 0, "not queued: nothing to dequeue");
    press(&app, &cookie, &task, false).await;
    // Paused again within the queue-state cache's 30 seconds: the read is GitHub's now.
    let done = press(&app, &cookie, &task, true).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(paused(&app).await);
    assert_eq!(
        dequeues(),
        1,
        "the PR enqueued since the first pause is taken out"
    );
}

#[tokio::test]
async fn pause_needs_csrf_and_auto_merge_on() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("shadow"), &[]).await;
    let page = app
        .post_form(
            &format!("/ui/tasks/{}/auto-merge", task.id),
            Some(&cookie),
            "pr=12&paused=true",
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(!paused(&app).await);

    // Off: no panel, no button, and a pause is refused.
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, None, &[]).await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        select_texts(&page, "#auto-merge").is_empty(),
        "{}",
        page.body
    );
    assert!(!page.text().contains("Pause auto-merge"));
    let refused = press(&app, &cookie, &task, true).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!paused(&app).await);
}

#[tokio::test]
async fn approval_is_csrf_checked_and_requires_a_complete_snapshot() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[]).await;
    let path = format!("/ui/tasks/{}/approval", task.id);
    let csrf = csrf_for(&app, &cookie).await;
    let no_csrf = app
        .post_form(
            &path,
            Some(&cookie),
            "pr=12&repo=acme%2Fplatform-infra&approved=true",
        )
        .await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    let incomplete = app
        .post_form(
            &path,
            Some(&cookie),
            &format!("csrf={csrf}&pr=12&repo=acme%2Fplatform-infra&approved=true"),
        )
        .await;
    assert_eq!(incomplete.status, StatusCode::UNPROCESSABLE_ENTITY);
    let key = key(&app, 12);
    assert!(
        app.state
            .store
            .engine_marks_of_rule(axle::delivery::engine::approval::APPROVAL_MARK_RULE, &[key])
            .await
            .unwrap()
            .is_empty()
    );
}

/// Records `reason` as PR `number`'s newest auto-merge decision.
#[allow(clippy::too_many_arguments)]
async fn decide(
    app: &App,
    task: &Task,
    number: i64,
    decision: DecisionKind,
    kind: Option<&str>,
    reason: &str,
    outcome: ActionOutcome,
    detail: serde_json::Value,
) {
    app.clock.advance(time::Duration::minutes(1));
    let k = key(app, number);
    app.state
        .store
        .record_engine_action(&EngineActionWrite {
            key: &k,
            head_sha: "aa1",
            rule: "auto_merge",
            task_id: Some(task.id.as_uuid()),
            decision,
            action_kind: kind,
            idempotency_key: None,
            reason,
            mode: ActionMode::Live,
            outcome,
            error_class: None,
            credential: None,
            detail: &detail,
            now: app.clock.now(),
            source: None,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn the_panel_says_why_each_pr_did_or_did_not_auto_merge() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[13]).await;
    let path = format!("/ui/tasks/{}", task.id);
    let state = |page: &Page, n: i64| page.attrs(&format!("#auto-merge-{n}"), "data-state");
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(state(&page, 12), ["undecided"], "{}", page.body);
    assert_eq!(state(&page, 13), ["undecided"]);
    assert!(!page.text().contains("Approve merge"));

    // A later gate: high risk, with the globs listed.
    decide(
        &app,
        &task,
        12,
        DecisionKind::Action,
        Some("note_auto_merge_blocked"),
        "auto-merge waits: …",
        ActionOutcome::Done,
        json!({ "reason": "PR #12 is high risk: `src/store/a.rs` matches `src/store/**`, `Cargo.toml` matches `Cargo.toml`" }),
    )
    .await;
    decide(
        &app,
        &task,
        13,
        DecisionKind::Skip,
        None,
        "ready, waiting on #12 (PR #12 is high risk: `src/store/a.rs` matches `src/store/**`)",
        ActionOutcome::Skipped,
        json!({}),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(state(&page, 12), ["blocked"]);
    assert!(page.text().contains("Approve merge"), "{}", page.body);
    assert!(
        page.text().contains("Approval needed again"),
        "{}",
        page.body
    );
    assert_eq!(
        select_texts(&page, "#auto-merge-12 [data-chip=auto-merge-blocked]"),
        ["Waits"]
    );
    assert_eq!(
        select_texts(&page, "#auto-merge-12 .auto-merge-globs li"),
        [
            "`src/store/a.rs` matches `src/store/**`",
            "`Cargo.toml` matches `Cargo.toml`"
        ]
    );
    // Two high-risk paths: a summary, the full reason behind "Show all".
    let summary = select_texts(&page, "#auto-merge-12 .auto-merge-reason details summary");
    assert_eq!(summary.len(), 1, "{summary:?}");
    assert!(
        summary[0].contains("High risk: 2 paths — `src/store/a.rs`, `Cargo.toml`"),
        "{summary:?}"
    );
    assert_eq!(state(&page, 13), ["waiting"]);
    assert!(
        select_texts(&page, "#auto-merge-13 .auto-merge-reason")[0]
            .starts_with("ready, waiting on #12")
    );

    // Shadow's would-merge, then the merge and the enqueue.
    decide(
        &app,
        &task,
        12,
        DecisionKind::Skip,
        None,
        "shadow: would merge #12, #13 (up to #13); nothing is sent in shadow",
        ActionOutcome::Skipped,
        json!({}),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(state(&page, 12), ["would-merge"]);
    assert_eq!(
        select_texts(&page, "#auto-merge-12 [data-chip=auto-merge-would-merge]"),
        ["Would merge (shadow)"]
    );
    decide(
        &app,
        &task,
        12,
        DecisionKind::Action,
        Some("merge_pr"),
        "PR #12 merged by auto-merge",
        ActionOutcome::Done,
        json!({}),
    )
    .await;
    decide(
        &app,
        &task,
        13,
        DecisionKind::Action,
        Some("merge_pr"),
        "already done (PR #13 added to the merge queue by auto-merge)",
        ActionOutcome::Skipped,
        json!({}),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(state(&page, 12), ["merged"]);
    assert_eq!(
        select_texts(&page, "#auto-merge-12 .auto-merge-reason"),
        ["PR #12 merged by auto-merge"]
    );
    assert_eq!(
        page.attrs("#auto-merge-12 a.pr-chip", "href"),
        [format!("https://github.com/{REPO}/pull/12")]
    );
    assert_eq!(state(&page, 13), ["queued"]);
    assert_eq!(
        select_texts(&page, "#auto-merge-13 .auto-merge-reason"),
        ["PR #13 added to the merge queue by auto-merge"]
    );
}

#[tokio::test]
async fn withdrawal_stays_available_for_a_standing_approval() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[]).await;
    let key = key(&app, 12);
    decide(
        &app,
        &task,
        12,
        DecisionKind::Action,
        Some("note_auto_merge_blocked"),
        "auto-merge waits: gate 6",
        ActionOutcome::Done,
        json!({"reason":"PR #12 is high risk: `src/store/a.rs` matches `src/store/**`"}),
    )
    .await;
    let detail = json!({
        "approved": true,
        "at": "2026-12-18T12:00:00Z",
        "scope": {"head":"aa1", "files":[{"path":"src/store/a.rs", "additions":2, "deletions":0}], "complete":true, "paths":[], "lines":2}
    });
    app.state
        .store
        .put_engine_mark(&axle::store::EngineMarkWrite {
            key: &key,
            head_sha: axle::delivery::engine::approval::APPROVAL_MARK_HEAD,
            rule: axle::delivery::engine::approval::APPROVAL_MARK_RULE,
            detail: &detail,
            now: app.clock.now(),
        })
        .await
        .unwrap();

    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.text().contains("Approval needed again"));
    assert!(page.text().contains("Withdraw approval"));

    // A newer decision no longer asks for approval, but the owner can still withdraw it.
    decide(
        &app,
        &task,
        12,
        DecisionKind::Action,
        Some("note_auto_merge_blocked"),
        "auto-merge waits: CI failing",
        ActionOutcome::Done,
        json!({"reason":"PR #12 CI is failing"}),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.text().contains("Approved"));
    assert!(page.text().contains("Withdraw approval"));
    assert!(!page.text().contains("Approve merge"));
}

/// The store calls of one task page render.
async fn page_calls(app: &App, cookie: &str, task: &Task) -> usize {
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get(format!("/ui/tasks/{}", task.id))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let t = res.headers()["server-timing"].to_str().unwrap().to_string();
    t.split("desc=\"")
        .nth(1)
        .and_then(|d| d.split(' ').next())
        .and_then(|n| n.parse().ok())
        .expect("a store call count")
}

#[tokio::test]
async fn the_panel_costs_two_reads_whatever_the_number_of_prs() {
    let mut extra_cost = Vec::new();
    for extra in [&[][..], &[13, 14][..]] {
        let stub = GithubStub::start().await;
        let (off, off_cookie, off_task) = fx(&stub, None, extra).await;
        let (on, on_cookie, on_task) = fx(&stub, Some("on"), extra).await;
        // Warm both settings caches, then count.
        page_calls(&off, &off_cookie, &off_task).await;
        page_calls(&on, &on_cookie, &on_task).await;
        let a = page_calls(&off, &off_cookie, &off_task).await;
        let b = page_calls(&on, &on_cookie, &on_task).await;
        extra_cost.push(b - a);
    }
    assert_eq!(extra_cost[0], extra_cost[1], "{extra_cost:?}");
    assert!(
        extra_cost[0] <= 2,
        "the PRs and one batched read of their marks: {extra_cost:?}"
    );
}

#[tokio::test]
async fn a_send_that_finished_without_merging_shows_as_failed() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[]).await;
    decide(
        &app,
        &task,
        12,
        DecisionKind::Action,
        Some("merge_pr"),
        "already done (failed for good: GitHub refused the merge)",
        ActionOutcome::Skipped,
        json!({}),
    )
    .await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        page.attrs("#auto-merge-12", "data-state"),
        ["failed"],
        "{}",
        page.body
    );
    assert_eq!(
        select_texts(&page, "#auto-merge-12 [data-chip=auto-merge-failed]"),
        ["Merge attempt failed"]
    );
}

/// The stack #12 ← #13 was queued through its top: pausing #12 (not queued itself) takes
/// #13 out of the queue too, since its queued merge would merge #12, and records that
/// dequeue on #13 so its removal is Axle's own and a resume re-arms the stack.
#[tokio::test]
async fn pausing_a_lower_pr_takes_the_queued_top_of_its_stack_out() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[13]).await;
    // The engine's snapshot has not seen the stack yet: GitHub's, read live, holds #13.
    stub.get(
        &format!("/repos/{REPO}/stacks?pull_request=12"),
        vec![StubResponse::ok(json!([{
            "id": 42, "number": 42, "open": true,
            "pull_requests": [
                {"number": 12, "state": "open", "merged_at": null},
                {"number": 13, "state": "open", "merged_at": null},
            ],
        }]))],
    );
    stub.get(
        &format!("/repos/{REPO}/pulls/13"),
        vec![StubResponse::ok(json!({
            "number": 13, "state": "open", "title": "Change",
            "html_url": format!("https://github.com/{REPO}/pull/13"),
            "merged_at": null, "merge_commit_sha": null,
            "head": { "ref": "feat/13", "sha": "cc3" },
            "base": { "ref": "feat/12", "repo": { "default_branch": "main" } },
            "mergeable": true, "mergeable_state": "clean", "draft": false,
            "node_id": "PR_kwDO13",
        }))],
    );
    // GitHub's queue, read live: #12 is not in it, #13 is.
    stub.on_body(
        "POST",
        "/graphql",
        "\"number\":12",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
        }))],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "\"number\":13",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}}
        }))],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "dequeuePullRequest",
        vec![StubResponse::ok(json!({
            "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_13"}}}
        }))],
    );
    let done = press(&app, &cookie, &task, true).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(paused(&app).await);
    let dequeues: Vec<serde_json::Value> = stub
        .requests()
        .into_iter()
        .filter(|r| r.body.contains("dequeuePullRequest"))
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect();
    assert_eq!(dequeues.len(), 1, "only the queued top");
    assert_eq!(dequeues[0]["variables"], json!({ "id": "PR_kwDO13" }));
    // Recorded on #13, which was never paused itself.
    let marks = app.state.store.engine_marks(&key(&app, 13)).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].rule, PAUSE_MARK_RULE);
    // Only the dequeue's fields: no `paused` member, so it is not paused.
    assert!(
        marks[0].detail.get(PAUSED).is_none(),
        "{:?}",
        marks[0].detail
    );
    assert!(!axle::delivery::engine::decide::auto_merge::pause_marked(
        &marks
    ));
    assert_eq!(marks[0].detail["dequeued_head"], json!("cc3"));
    assert!(marks[0].detail["dequeued_at"].is_string());
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        page.text()
            .contains("PR #13 above it, queued with it, taken out of the merge queue"),
        "{}",
        page.body
    );
}

/// A second Pause (from another open page) keeps the dequeue the first one recorded, so
/// Resume still recognises Axle's own removal and re-arms the PR.
#[tokio::test]
async fn a_repeated_pause_keeps_the_recorded_dequeue() {
    let stub = GithubStub::start().await;
    let (app, cookie, task) = fx(&stub, Some("on"), &[]).await;
    stub.get(
        &format!("/repos/{REPO}/pulls/12"),
        vec![StubResponse::ok(json!({
            "number": 12, "state": "open", "title": "Change",
            "html_url": format!("https://github.com/{REPO}/pull/12"),
            "merged_at": null, "merge_commit_sha": null,
            "head": { "ref": "feat/12", "sha": "aa1" },
            "base": { "ref": "main", "repo": { "default_branch": "main" } },
            "mergeable": true, "mergeable_state": "clean", "draft": false,
            "node_id": "PR_kwDO12",
        }))],
    );
    // Queued at the first Pause, out of the queue at the second.
    stub.on_body(
        "POST",
        "/graphql",
        "mergeQueueEntry { state",
        vec![
            StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}}
            })),
            StubResponse::ok(json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
            })),
        ],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "dequeuePullRequest",
        vec![StubResponse::ok(json!({
            "data": {"dequeuePullRequest": {"mergeQueueEntry": {"id": "MQE_1"}}}
        }))],
    );
    press(&app, &cookie, &task, true).await;
    let first = app.state.store.engine_marks(&key(&app, 12)).await.unwrap();
    let dequeued_at = first[0].detail["dequeued_at"].clone();
    assert!(dequeued_at.is_string());
    press(&app, &cookie, &task, true).await;
    let marks = app.state.store.engine_marks(&key(&app, 12)).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].detail[PAUSED], json!(true));
    assert_eq!(marks[0].detail["dequeued_head"], json!("aa1"));
    assert_eq!(marks[0].detail["dequeued_at"], dequeued_at);
    press(&app, &cookie, &task, false).await;
    let marks = app.state.store.engine_marks(&key(&app, 12)).await.unwrap();
    assert_eq!(marks[0].detail[PAUSED], json!(false));
    assert_eq!(marks[0].detail["dequeued_head"], json!("aa1"));
    assert_eq!(marks[0].detail["dequeued_at"], dequeued_at);
    assert!(
        axle::delivery::engine::decide::auto_merge::resumed_after_own_dequeue(&marks, "aa1")
            .is_some()
    );
}
