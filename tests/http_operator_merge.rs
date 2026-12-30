//! Merge from the app over the operator API (`docs/operator-api.md`, "Merge"):
//! `GET/POST /v1/operator/tasks/{id}/merge`, its `request_id` idempotency and its 409 codes,
//! and the one "Ready to merge" card per stack that `GET /v1/operator/needs` lists.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::{
    Access, ChangedFile, CheckRollup, Person, PrSnapshot, Review, Verdict,
};
use axle::delivery::engine::perform::ServicePerformer;
use axle::delivery::engine::registry::ActionHandlers;
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::delivery::github::credentials::ByPurpose;
use axle::domain::{
    DeliveryStage, EnrollmentPurpose, OperatorRole, PrState, ProjectId, SessionId, TaskId,
};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask};
use axle::settings::SettingScope;
use axle::store::{SnapshotWrite, Store};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::github_stub::{GithubStub, StubResponse};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;
use tower::ServiceExt;

const T0: OffsetDateTime = datetime!(2026-12-29 9:00 UTC);
const R1: &str = "00000000-0000-4000-8000-0000000000d1";
const R2: &str = "00000000-0000-4000-8000-0000000000d2";

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

struct Fx {
    clock: Arc<TestClock>,
    stub: GithubStub,
    state: AppState,
    router: Router,
    project: ProjectId,
    owner: Resolved,
}

async fn fx(store: Arc<dyn Store>) -> Fx {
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
    let (tok, _) = state.auth.create("test").await.unwrap();
    let owner = IdentityService::resolve(
        &*state.store,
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
    let f = Fx {
        router: router(state.clone()),
        clock,
        stub,
        state,
        project: project.id,
        owner,
    };
    let scope = SettingScope::Project(f.project);
    f.set(scope, "delivery.allow_ui_merge", json!(true)).await;
    f.set(
        scope,
        "delivery.auto_merge_tiers",
        json!({"high": ["src/store/**"], "low": ["docs/**"], "default": "high"}),
    )
    .await;
    f
}

/// The engine's snapshot of PR `n`: open, CI passing, `files`, a clean Codex review.
fn snap(n: i64, source: &str, target: &str, head: &str, files: &[&str]) -> PrSnapshot {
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
        "taken_at": "2026-12-29T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    s.change.files = files
        .iter()
        .map(|p| ChangedFile {
            path: (*p).into(),
            additions: 3,
            deletions: 0,
            change: "modified".into(),
            previous_path: None,
        })
        .collect();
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
    fn host(&self) -> String {
        axle::delivery::engine::github::github_host(&self.state.config.github.api_url)
    }

    async fn set(&self, scope: SettingScope, key: &str, v: Value) {
        axle::service::settings::set(&*self.state.store, self.state.clock.now(), scope, key, &v)
            .await
            .unwrap();
    }

    /// A delivering task holding PRs `prs` (`(number, head branch, base branch, head,
    /// files)`), each with its row and the engine's snapshot.
    async fn task(&self, prs: &[(i64, &str, &str, String, &[&str])]) -> TaskId {
        let t = self
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project,
                    title: format!("t{}", prs[0].0),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, t.id).await.unwrap();
        for (n, h, b, head, files) in prs {
            self.state
                .delivery
                .link_pr(
                    Caller::Human,
                    t.id,
                    &format!("https://github.com/acme/web/pull/{n}"),
                )
                .await
                .unwrap();
            self.pr(*n, h, b, head, files).await;
        }
        self.state
            .tasks
            .complete(&self.owner, t.id, Completion::default())
            .await
            .unwrap();
        t.id
    }

    /// PR `n`'s row and snapshot at `head`.
    async fn pr(&self, n: i64, h: &str, b: &str, head: &str, files: &[&str]) {
        self.state
            .store
            .update_pr_snapshot(
                &axle::store::PrSnapshot {
                    repo: "acme/web".into(),
                    number: n,
                    state: PrState::Open,
                    title: format!("PR {n}"),
                    head_ref: h.into(),
                    head_sha: head.into(),
                    base_ref: b.into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: Some("clean".into()),
                    opened_at: None,
                },
                self.state.clock.now(),
            )
            .await
            .unwrap();
        self.store_snap(&snap(n, h, b, head, files)).await;
    }

    async fn store_snap(&self, s: &PrSnapshot) {
        // Under the host the delivery service keys PRs by (the stub's).
        let mut s = s.clone();
        s.repo.host = self.host();
        let s = &s;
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

    async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let res = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A paired phone's operator token (`device`).
    async fn device(&self) -> String {
        let issued = self
            .state
            .enroll
            .issue_code_for("my phone", EnrollmentPurpose::Operator)
            .await
            .unwrap();
        let req = Request::builder()
            .method("POST")
            .uri("/v1/enroll")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"code": issued.code, "host": "pixel", "purpose": "operator"}).to_string(),
            ))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        v["token"].as_str().unwrap().to_string()
    }

    /// An operator token with `role`, through the device login.
    async fn operator(&self, role: OperatorRole) -> String {
        let post = |path: &str, body: Value| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let read = |res: axum::response::Response| async move {
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };
        let start = read(
            self.router
                .clone()
                .oneshot(post(
                    "/v1/login/start",
                    json!({"host": "viewer", "purpose": "operator"}),
                ))
                .await
                .unwrap(),
        )
        .await;
        let found = self
            .state
            .enroll
            .lookup_user_code(start["user_code"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            self.state
                .enroll
                .decide_as(found.id, true, Some(role))
                .await
                .unwrap()
        );
        self.clock.advance(time::Duration::seconds(8));
        let polled = read(
            self.router
                .clone()
                .oneshot(post(
                    "/v1/login/poll",
                    json!({"device_code": start["device_code"], "purpose": "operator"}),
                ))
                .await
                .unwrap(),
        )
        .await;
        polled["token"].as_str().unwrap().to_string()
    }

    async fn pass(&self) {
        self.clock.advance(time::Duration::minutes(1));
        let providers = self.state.github.clone().expect("a GitHub credential");
        let performer = Arc::new(ServicePerformer::new(
            self.state.delivery.clone(),
            self.state.merger.clone(),
            Arc::new(ActionHandlers::new()),
        ));
        let log: LogSink = Arc::new(|_| {});
        RulePass::new(
            self.state.store.clone(),
            self.state.clock.clone(),
            self.host(),
            Some(Arc::new(ByPurpose(providers))),
            Arc::new(Codex),
            log,
        )
        .with_live(performer)
        .run()
        .await;
    }

    fn mergeable(&self, n: i64, head: &str) {
        self.stub.get(
            &format!("/repos/acme/web/pulls/{n}"),
            vec![StubResponse::ok(json!({
                "number": n, "state": "open", "title": "Change",
                "html_url": format!("https://github.com/acme/web/pull/{n}"),
                "merged_at": null, "merge_commit_sha": null,
                "head": { "ref": format!("f{n}"), "sha": head },
                "base": { "ref": "main", "repo": { "default_branch": "main" } },
                "mergeable": true, "mergeable_state": "clean", "draft": false,
                "node_id": format!("PR_kwDOacme{n}"),
            }))],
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
        self.stub.on(
            "PUT",
            &format!("/repos/acme/web/pulls/{n}/merge-async"),
            vec![StubResponse::ok(
                json!({ "status": "merged", "details": { "sha": "c".repeat(40) } }),
            )],
        );
        self.stub.get(
            "/repos/acme/web/pulls?state=all&sort=updated&direction=desc&per_page=50",
            vec![StubResponse::ok(json!([]))],
        );
    }

    fn puts(&self) -> Vec<Value> {
        self.stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "PUT")
            .map(|r| serde_json::from_str(&r.body).unwrap())
            .collect()
    }

    async fn ready_cards(&self, token: &str) -> Vec<Value> {
        let (status, needs) = self.call("GET", "/v1/operator/needs", token, None).await;
        assert_eq!(status, StatusCode::OK, "{needs}");
        needs["needs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["need"] == "ready-to-merge")
            .cloned()
            .collect()
    }
}

store_matrix!(
    operator_merge_single_pr,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let head = sha('a');
        let task = f
            .task(&[(9, "f9", "main", head.clone(), &["docs/a.md"])])
            .await;
        let device = f.device().await;
        let teammate = f.operator(OperatorRole::Teammate).await;
        let path = format!("/v1/operator/tasks/{task}/merge");
        let (status, view) = f.call("GET", &path, &teammate, None).await;
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(view["state"], "ready", "{view}");
        assert_eq!(
            (view["ready"].as_u64(), view["total"].as_u64()),
            (Some(1), Some(1))
        );
        assert_eq!(view["button"], "Merge PR");
        let body = json!({"request_id": R1, "fingerprint": view["fingerprint"]});

        // A teammate reads, but cannot merge.
        let (status, refused) = f.call("POST", &path, &teammate, Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
        assert_eq!(refused["error"], "insufficient_role");

        let (status, first) = f.call("POST", &path, &device, Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["prs"], json!([9]));
        let (status, again) = f.call("POST", &path, &device, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again, first, "a retry answers the same acknowledgment");
        let (_, merging) = f.call("GET", &path, &teammate, None).await;
        assert_eq!(merging["state"], "merging", "{merging}");
        assert_eq!(merging["request_id"], R1);

        f.mergeable(9, &head);
        f.pass().await;
        let puts = f.puts();
        assert_eq!(puts.len(), 1, "one merge request");
        assert_eq!(puts[0]["sha"], head.as_str(), "the head is pinned");
        let (_, detail) = f
            .call("GET", &format!("/v1/operator/tasks/{task}"), &device, None)
            .await;
        let merged: Vec<&Value> = detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "merged_from_ui")
            .collect();
        assert_eq!(merged.len(), 1, "{detail}");
        assert!(
            merged[0]["via"].is_string(),
            "via the device: {}",
            merged[0]
        );
    }
);

store_matrix!(owner_merge_refuses_untracked_repo, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let task = f.task(&[(9, "f9", "main", sha('a'), &["docs/a.md"])]).await;
    let device = f.device().await;
    let path = format!("/v1/operator/tasks/{task}/merge");
    let (_, view) = f.call("GET", &path, &device, None).await;
    let body = json!({"request_id": R2, "fingerprint": view["fingerprint"]});
    let queued_before = f.state.store.list_engine_work(10).await.unwrap();

    let mut delivery = f
        .state
        .store
        .get_project_delivery(f.project)
        .await
        .unwrap()
        .unwrap();
    delivery.github_enabled = false;
    f.state
        .store
        .set_project_delivery(&delivery, None, None)
        .await
        .unwrap();
    let (status, refused) = f.call("POST", &path, &device, Some(body.clone())).await;
    assert_eq!(
        (status, &refused["error"]),
        (StatusCode::CONFLICT, &json!("merge_unavailable")),
        "{refused}"
    );
    assert!(
        refused["detail"].as_str().is_some_and(|m| !m.is_empty()),
        "{refused}"
    );
    let key = axle::store::PrKey {
        forge: "github".into(),
        host: f.host(),
        repo_path: "acme/web".into(),
        number: 9,
    };
    assert!(f.state.store.engine_marks(&key).await.unwrap().is_empty());
    assert_eq!(
        f.state.store.list_engine_work(10).await.unwrap(),
        queued_before,
        "refusing an untracked repo must not change existing engine work"
    );

    delivery.github_enabled = true;
    f.state
        .store
        .set_project_delivery(&delivery, None, None)
        .await
        .unwrap();
    let (status, accepted) = f.call("POST", &path, &device, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
});

store_matrix!(
    owner_merge_wakes_idle_repo,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let head = sha('a');
        let task = f
            .task(&[(9, "f9", "main", head.clone(), &["docs/a.md"])])
            .await;
        f.mergeable(9, &head);
        f.stub.on(
            "POST",
            "/graphql",
            vec![StubResponse::ok(json!({"data": {
                "rateLimit": {"cost": 1, "remaining": 4999,
                    "resetAt": "2026-12-29T10:00:00Z"},
                "repository": {"defaultBranchRef": {"name": "main"},
                    "pullRequests": {"pageInfo": {"hasNextPage": false, "endCursor": "c"},
                        "nodes": [{
                            "id": "PR_9", "number": 9, "title": "Change", "state": "OPEN",
                            "isDraft": false, "author": {"__typename": "User", "login": "octo"},
                            "headRefName": "f9", "headRefOid": head.clone(),
                            "baseRefName": "main", "baseRefOid": "base",
                            "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                            "reviews": {"totalCount": 1, "nodes": [{
                                "id": "R_9", "author": {"__typename": "Bot",
                                    "login": "chatgpt-codex-connector[bot]"},
                                "state": "COMMENTED", "submittedAt": "2026-12-29T09:00:00Z",
                                "commit": {"oid": head.clone()}, "comments": {"totalCount": 0}
                            }]},
                            "latestHeadCheck": {"nodes": [{"commit": {
                                "statusCheckRollup": {"state": "SUCCESS",
                                    "contexts": {"pageInfo": {"hasNextPage": false}, "nodes": []}}
                            }}]}
                        }]}
                }
            }}))],
        );
        let engine =
            Arc::new(axle::delivery::engine::runner::Engine::from_state(&f.state).unwrap());
        let shutdown = axle::http::Shutdown::new();
        let runner = tokio::spawn(engine.run(shutdown.clone()));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if f.state.store.last_engine_pass().await.unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup reconciliation completes before the owner request");
        let repo_key = axle::store::PrKey {
            forge: "github".into(),
            host: f.host(),
            repo_path: "acme/web".into(),
            number: axle::store::REPO_WORK,
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if f.state
                    .store
                    .engine_work(&repo_key)
                    .await
                    .unwrap()
                    .is_none()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup reconciliation has drained its repo item");
        assert!(f.puts().is_empty(), "startup reconciliation did not merge");

        let device = f.device().await;
        let path = format!("/v1/operator/tasks/{task}/merge");
        let (_, view) = f.call("GET", &path, &device, None).await;
        let (status, accepted) = f
            .call(
                "POST",
                &path,
                &device,
                Some(json!({
                    "request_id": R2,
                    "fingerprint": view["fingerprint"],
                    "approve_high_risk": true
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if f.puts().len() == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the idle running engine observes and sends the approved head promptly");
        assert_eq!(f.puts()[0]["sha"], head);
        shutdown.trigger();
        runner.await.unwrap();
    }
);

store_matrix!(owner_merge_survives_engine_restart, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let task = f.task(&[(9, "f9", "main", sha('a'), &["docs/a.md"])]).await;
    // GitHub repository paths are case insensitive. Project registration can retain the
    // user's capitalization while task links and snapshots use normalized casing.
    let mut delivery = f
        .state
        .store
        .get_project_delivery(f.project)
        .await
        .unwrap()
        .unwrap();
    delivery.repo = Some("AcMe/Web".into());
    f.state
        .store
        .set_project_delivery(&delivery, None, None)
        .await
        .unwrap();
    let device = f.device().await;
    let path = format!("/v1/operator/tasks/{task}/merge");
    let (_, view) = f.call("GET", &path, &device, None).await;
    let (status, accepted) = f
        .call(
            "POST",
            &path,
            &device,
            Some(json!({
                "request_id": R2,
                "fingerprint": view["fingerprint"],
                "approve_high_risk": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let repo_key = axle::store::PrKey {
        forge: "github".into(),
        host: f.host(),
        repo_path: "acme/web".into(),
        number: axle::store::REPO_WORK,
    };
    assert!(
        f.state
            .store
            .engine_work(&repo_key)
            .await
            .unwrap()
            .is_some()
    );

    // A new worker process starts from persisted manual work; no periodic pass is due.
    f.mergeable(9, &sha('a'));
    f.stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 4999,
                "resetAt": "2026-12-29T10:00:00Z"},
            "repository": {"defaultBranchRef": {"name": "main"},
                "pullRequests": {"pageInfo": {"hasNextPage": false, "endCursor": "c"},
                    "nodes": [{
                        "id": "PR_9", "number": 9, "title": "Change", "state": "OPEN",
                        "isDraft": false, "author": {"__typename": "User", "login": "octo"},
                        "headRefName": "f9", "headRefOid": sha('a'),
                        "baseRefName": "main", "baseRefOid": "base",
                        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                        "reviews": {"totalCount": 1, "nodes": [{
                            "id": "R_9", "author": {"__typename": "Bot",
                                "login": "chatgpt-codex-connector[bot]"},
                            "state": "COMMENTED", "submittedAt": "2026-12-29T09:00:00Z",
                            "commit": {"oid": sha('a')}, "comments": {"totalCount": 0}
                        }]},
                        "latestHeadCheck": {"nodes": [{"commit": {
                            "statusCheckRollup": {"state": "SUCCESS",
                                "contexts": {"pageInfo": {"hasNextPage": false}, "nodes": []}}
                        }}]}
                    }]}
            }
        }}))],
    );
    let worker = axle::delivery::engine::runner::Engine::from_state(&f.state).unwrap();
    let report = worker.tick_once(false).await;
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(f.puts().len(), 1, "the fresh worker sends one merge");
    assert!(
        f.state
            .store
            .engine_work(&repo_key)
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(
    owner_merge_enqueue_failure,
    |store: Arc<dyn Store>| async move {
        let failing = common::pausing_store::PausingStore::new(store);
        let f = fx(failing.clone()).await;
        let task = f
            .task(&[
                (9, "f9", "main", sha('a'), &["docs/a.md"]),
                (10, "f10", "f9", sha('b'), &["docs/b.md"]),
            ])
            .await;
        let device = f.device().await;
        let path = format!("/v1/operator/tasks/{task}/merge");
        let (_, view) = f.call("GET", &path, &device, None).await;
        assert_eq!(
            view["total"], 2,
            "the failure case exercises both PRs: {view}"
        );
        assert_eq!(view["ready"], 2, "both PRs should be ready: {view}");
        let body = json!({"request_id": R2, "fingerprint": view["fingerprint"]});
        let queued_before = f.state.store.list_engine_work(10).await.unwrap();

        failing.fail_once("put_engine_mark_and_enqueue");
        let (status, failed) = f.call("POST", &path, &device, Some(body.clone())).await;
        assert!(status.is_server_error(), "{status}: {failed}");
        let keys = [9, 10].map(|number| axle::store::PrKey {
            forge: "github".into(),
            host: f.host(),
            repo_path: "acme/web".into(),
            number,
        });
        for key in &keys {
            assert!(f.state.store.engine_marks(key).await.unwrap().is_empty());
        }
        assert_eq!(
            f.state.store.list_engine_work(10).await.unwrap(),
            queued_before,
            "a failed atomic enqueue must leave existing engine work unchanged"
        );

        let (status, accepted) = f.call("POST", &path, &device, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        for key in &keys {
            assert_eq!(f.state.store.engine_marks(key).await.unwrap().len(), 1);
        }
        let work = f.state.store.list_engine_work(10).await.unwrap();
        assert_eq!(work.len(), 1, "one durable repo item after retry");
        assert_eq!(work[0].key.number, axle::store::REPO_WORK);
        assert_eq!(work[0].origin, axle::store::WorkOrigin::Manual);
    }
);

store_matrix!(
    operator_merge_conflicts,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let head = sha('a');
        let task = f
            .task(&[(9, "f9", "main", head.clone(), &["docs/a.md"])])
            .await;
        let risky = f
            .task(&[(10, "f10", "main", sha('b'), &["src/store/x.rs"])])
            .await;
        let device = f.device().await;
        let path = format!("/v1/operator/tasks/{task}/merge");
        let (_, old) = f.call("GET", &path, &device, None).await;

        // A push moves the head: the fingerprint read before it is stale.
        f.pr(9, "f9", "main", &sha('c'), &["docs/a.md"]).await;
        let (status, body) = f
            .call(
                "POST",
                &path,
                &device,
                Some(json!({"request_id": R1, "fingerprint": old["fingerprint"]})),
            )
            .await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::CONFLICT, &json!("card_changed"))
        );
        f.pass().await;
        assert!(f.puts().is_empty(), "nothing sent");

        // An accepted id used again against another task.
        let (_, now) = f.call("GET", &path, &device, None).await;
        let (status, ok) = f
            .call(
                "POST",
                &path,
                &device,
                Some(json!({"request_id": R1, "fingerprint": now["fingerprint"]})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{ok}");
        let other = format!("/v1/operator/tasks/{risky}/merge");
        let (_, r) = f.call("GET", &other, &device, None).await;
        let (status, body) = f
            .call(
                "POST",
                &other,
                &device,
                Some(json!({"request_id": R1, "fingerprint": r["fingerprint"]})),
            )
            .await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::CONFLICT, &json!("request_id_reused"))
        );

        // High risk without approve_high_risk.
        assert_eq!(r["risk"], "high", "{r}");
        assert_eq!(r["approval_required"], true);
        let (status, body) = f
            .call(
                "POST",
                &other,
                &device,
                Some(json!({"request_id": R2, "fingerprint": r["fingerprint"]})),
            )
            .await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::CONFLICT, &json!("approval_required"))
        );
    }
);

store_matrix!(needs_one_card_per_stack_with_ready_prefix, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    // Auto-merge on: it takes the lone low-risk PR, never the high-risk stack.
    f.set(
        SettingScope::Project(f.project),
        "delivery.auto_merge",
        json!("on"),
    )
    .await;
    f.task(&[
        (1, "f1", "main", sha('a'), &["docs/a.md"]),
        (2, "f2", "f1", sha('b'), &["src/store/x.rs"]),
    ])
    .await;
    f.task(&[
        (3, "f3", "f2", sha('c'), &["docs/c.md"]),
        (4, "f4", "f3", sha('d'), &["docs/d.md"]),
    ])
    .await;
    let mut s3 = snap(3, "f3", "f2", &sha('c'), &["docs/c.md"]);
    s3.checks.rollup = CheckRollup::Failing;
    f.store_snap(&s3).await;
    f.task(&[(9, "f9", "main", sha('e'), &["docs/e.md"])]).await;
    let device = f.device().await;

    let cards = f.ready_cards(&device).await;
    assert_eq!(cards.len(), 1, "one card per stack, none for #9: {cards:?}");
    let m = &cards[0]["merge"];
    assert_eq!(
        (m["ready"].as_u64(), m["total"].as_u64()),
        (Some(2), Some(4)),
        "{m}"
    );
    assert_eq!(m["holding"], "PR #3: CI is failing");
    assert_eq!(m["risk"], "high");
    assert_eq!(m["button"], "Merge 2 PRs");
    assert_eq!(
        m["prs"][1]["high_paths"],
        json!(["`src/store/x.rs` matches `src/store/**`"])
    );
    assert_eq!(m["prs"][2]["state"], "CI is failing");
    let (key, fp) = (cards[0]["key"].clone(), cards[0]["fingerprint"].clone());
    assert_eq!(fp, m["fingerprint"]);

    // #3's CI turns green: the same card, the whole stack ready, a new fingerprint.
    f.store_snap(&snap(3, "f3", "f2", &sha('c'), &["docs/c.md"]))
        .await;
    let cards = f.ready_cards(&device).await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["key"], key);
    assert_ne!(cards[0]["fingerprint"], fp);
    assert_eq!(cards[0]["merge"]["ready"], 4);
    assert_eq!(cards[0]["merge"]["button"], "Merge stack (4 PRs)");
});

store_matrix!(operator_merge_retry_after_cancel, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store).await;
    let task = f.task(&[(9, "f9", "main", sha('a'), &["docs/a.md"])]).await;
    let device = f.device().await;
    let path = format!("/v1/operator/tasks/{task}/merge");
    let (_, view) = f.call("GET", &path, &device, None).await;
    let body = json!({"request_id": R1, "fingerprint": view["fingerprint"]});
    let (status, first) = f.call("POST", &path, &device, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["prs"], json!([9]));
    let (status, done) = f
        .call("POST", &format!("{path}/cancel"), &device, Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let (_, after) = f.call("GET", &path, &device, None).await;
    assert_eq!(after["state"], "ready", "{after}");
    // The retry answers what was accepted, though the cancel withdrew its marks.
    let (status, again) = f.call("POST", &path, &device, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, first);
});

store_matrix!(
    operator_merge_one_request_id_for_two_tasks_at_once,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let a = f.task(&[(9, "f9", "main", sha('a'), &["docs/a.md"])]).await;
        let b = f
            .task(&[(10, "f10", "main", sha('b'), &["docs/b.md"])])
            .await;
        let device = f.device().await;
        let (pa, pb) = (
            format!("/v1/operator/tasks/{a}/merge"),
            format!("/v1/operator/tasks/{b}/merge"),
        );
        let (_, va) = f.call("GET", &pa, &device, None).await;
        let (_, vb) = f.call("GET", &pb, &device, None).await;
        let ((sa, ba), (sb, bb)) = tokio::join!(
            f.call(
                "POST",
                &pa,
                &device,
                Some(json!({"request_id": R1, "fingerprint": va["fingerprint"]})),
            ),
            f.call(
                "POST",
                &pb,
                &device,
                Some(json!({"request_id": R1, "fingerprint": vb["fingerprint"]})),
            ),
        );
        let mut answers = [(sa, ba, 9), (sb, bb, 10)];
        answers.sort_by_key(|(s, _, _)| *s);
        let [(won, _, winner), (lost, body, loser)] = answers;
        assert_eq!(won, StatusCode::OK);
        assert_eq!(
            (lost, &body["error"]),
            (StatusCode::CONFLICT, &json!("request_id_reused"))
        );
        let marked = |n: i64| {
            let key = axle::store::PrKey {
                forge: "github".into(),
                host: f.host(),
                repo_path: "acme/web".into(),
                number: n,
            };
            let store = f.state.store.clone();
            async move {
                store
                    .engine_marks(&key)
                    .await
                    .unwrap()
                    .iter()
                    .any(|m| m.rule == "owner_merge")
            }
        };
        assert!(marked(winner).await, "the winner's PR is marked");
        assert!(!marked(loser).await, "no mark on the loser's PR");
    }
);

store_matrix!(
    operator_merge_takes_over_an_abandoned_reservation,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let task = f.task(&[(9, "f9", "main", sha('a'), &["docs/a.md"])]).await;
        let device = f.device().await;
        let path = format!("/v1/operator/tasks/{task}/merge");
        let (_, view) = f.call("GET", &path, &device, None).await;
        let body = json!({"request_id": R1, "fingerprint": view["fingerprint"]});
        let (status, first) = f.call("POST", &path, &device, Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        // A reservation left by a server that stopped before writing a mark: the same id
        // waits while it is fresh, and takes it over once it is old.
        let (_, after) = f
            .call("POST", &format!("{path}/cancel"), &device, Some(json!({})))
            .await;
        assert_eq!(after["ok"], true);
        let (_, view) = f.call("GET", &path, &device, None).await;
        let body = json!({"request_id": R2, "fingerprint": view["fingerprint"]});
        let me = f
            .state
            .store
            .operator_task_dispatch(
                {
                    let (_, me) = f.call("GET", "/v1/operator/me", &device, None).await;
                    me["token_id"].as_str().unwrap().parse().unwrap()
                },
                R1.parse().unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
        let stale = axle::store::OperatorTaskDispatch {
            request_id: R2.parse().unwrap(),
            payload:
                json!({"merge": {"fingerprint": view["fingerprint"], "approve_high_risk": false}})
                    .to_string(),
            completed: false,
            created_at: f.state.clock.now(),
            ..me
        };
        assert!(
            f.state
                .store
                .insert_operator_task_dispatch(&stale)
                .await
                .unwrap()
        );
        let (status, busy) = f.call("POST", &path, &device, Some(body.clone())).await;
        assert_eq!(
            (status, &busy["error"]),
            (StatusCode::CONFLICT, &json!("merge_in_progress"))
        );
        f.clock.advance(time::Duration::minutes(3));
        let (status, taken) = f.call("POST", &path, &device, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{taken}");
        assert_eq!(taken["prs"], json!([9]));
    }
);
