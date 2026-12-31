//! Fleets in the UI (plan `2026-12-21-fleets-2-run-queue-and-node.md` §8): the Fleet page,
//! Connect a node, the run page, Run on fleet on the task page, Cancel and Retry, the board's
//! words and the fleet's Needs you cards.

use super::*;
use axle::clock::Clock;
use axle::domain::{EnrollmentPurpose, FleetNodeId, TokenId};
use axle::store::{ClaimOffer, FleetRun, HarnessOffer, HeartbeatReport, RunFinish, RunStatus};

/// A node enrolled with a node code that heartbeats now, offering Claude Code (`login`:
/// `ok` or `needs_login`).
async fn node(app: &App, name: &str, login: &str) -> FleetNodeId {
    labelled_node(app, name, login, &[]).await
}

/// `node`, reporting `labels`.
async fn labelled_node(app: &App, name: &str, login: &str, labels: &[&str]) -> FleetNodeId {
    let issued = app
        .state
        .enroll
        .issue_code_for(name, EnrollmentPurpose::Node)
        .await
        .unwrap();
    let (_, id) = app
        .state
        .enroll
        .exchange_for(&issued.code, name, None, EnrollmentPurpose::Node)
        .await
        .unwrap()
        .expect("code redeemed");
    let id = id.expect("a node");
    app.state
        .store
        .fleet_heartbeat(
            id,
            &HeartbeatReport {
                harnesses: vec![HarnessOffer {
                    name: "claude-code".into(),
                    version: "2.1.351 (Claude Code)".into(),
                    login: login.into(),
                    account_ref: None,
                }],
                capacity: 2,
                labels: labels.iter().map(|l| l.to_string()).collect(),
                active: Vec::new(),
                version: "0.9.0".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                permission_profile: "sandboxed".into(),
                drain: None,
                now: app.clock.now(),
            },
        )
        .await
        .unwrap()
        .expect("heartbeat recorded");
    id
}

/// An open task in the GitHub project `WEB_APP`.
async fn github_task(app: &App, title: &str) -> Task {
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    app.task(&a, title, None).await
}

async fn queue(app: &App, task: TaskId) -> FleetRun {
    axle::http::fleet::service(&app.state)
        .request_run(task, None, "human")
        .await
        .unwrap()
}

#[tokio::test]
async fn fleet_page_lists_nodes_runs_and_the_no_key_banner() {
    let app = app().await;
    let cookie = app.login().await;
    node(&app, "macmini", "ok").await;
    let task = github_task(&app, "Fix the login form").await;
    let run = queue(&app, task.id).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = page.text();
    for want in [
        "macmini",
        "Online",
        "Claude Code",
        "Signed in",
        "0 of 2 busy",
        "Sandboxed: edits and listed commands only",
        "Fix the login form",
        "Queued",
        "to give runs short-lived App tokens",
    ] {
        assert!(text.contains(want), "{want:?} missing: {text}");
    }
    assert_eq!(
        page.attrs("a[href^='/ui/runs/']", "href"),
        [format!("/ui/runs/{}", run.id)]
    );
    // Every node action is a labelled button.
    let buttons = select_texts(&page, ".fleet-node button");
    assert!(buttons.iter().any(|b| b == "Drain"), "{buttons:?}");
    assert!(
        buttons.iter().any(|b| b.starts_with("Remove")),
        "{buttons:?}"
    );
}

#[tokio::test]
async fn fleet_credential_form_saves_bedrock_azure_and_vertex_with_bindings() {
    let app = app_with(|config| {
        config.secret_key = Some(
            axle::delivery::seal::SecretKey::from_base64(
                "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=",
            )
            .unwrap(),
        );
    })
    .await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;

    for (provider, provider_fields) in [
        (
            "amazon-bedrock",
            vec![("bearer_token", "bedrock-token"), ("region", "us-east-1")],
        ),
        (
            "azure",
            vec![("api_key", "foundry-key"), ("resource", "my-resource")],
        ),
        (
            "google-vertex",
            vec![
                (
                    "service_account_json",
                    r#"{"type":"service_account","project_id":"my-project"}"#,
                ),
                ("project", "my-project"),
                ("region", "us-central1"),
            ],
        ),
    ] {
        let mut fields = vec![("provider", provider)];
        fields.extend(provider_fields);
        let saved = app
            .post_form(
                "/ui/fleet/credentials",
                Some(&cookie),
                &form(&csrf, &fields),
            )
            .await;
        assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    }

    let page = app.get("/ui/fleet", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = page.text();
    for provider in ["amazon-bedrock", "azure", "google-vertex"] {
        assert!(text.contains(provider), "{provider} missing: {text}");
    }
    for field in [
        "bearer_token",
        "service_account_json",
        "region",
        "resource",
        "project",
    ] {
        assert_eq!(
            page.attrs(
                &format!("form[action='/ui/fleet/credentials'] [name='{field}']"),
                "name"
            )
            .len(),
            1
        );
    }
    assert!(text.contains("Amazon Bedrock → Claude Code"), "{text}");
    assert!(text.contains("Azure Foundry → Claude Code"), "{text}");
    assert!(text.contains("Google Vertex AI → Claude Code"), "{text}");

    let azure_id = app
        .state
        .store
        .fleet_credentials()
        .await
        .unwrap()
        .into_iter()
        .find(|credential| credential.provider == "azure")
        .unwrap()
        .id;
    let rotated = app
        .post_form(
            "/ui/fleet/credentials",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("credential_id", &azure_id),
                    ("provider", "anthropic"),
                    ("api_key", "replacement-foundry-key"),
                    ("resource", "my-resource-v2"),
                ],
            ),
        )
        .await;
    assert_eq!(rotated.status, StatusCode::SEE_OTHER, "{}", rotated.body);
    let azure = app
        .state
        .store
        .fleet_credentials()
        .await
        .unwrap()
        .into_iter()
        .find(|credential| credential.id == azure_id)
        .unwrap();
    assert_eq!(azure.provider, "azure");
    assert_eq!(azure.config_version, 2);
    assert_eq!(
        azure.config,
        serde_json::json!({ "resource": "my-resource-v2" })
    );
}

#[tokio::test]
async fn connect_a_node_shows_the_enroll_and_service_commands_once() {
    const { assert!(axle::ui::fleet::NODE_CLI_AVAILABLE) };
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let bad = app
        .post_form(
            "/ui/fleet/connect",
            Some(&cookie),
            &form(&csrf, &[("name", "mac mini; rm")]),
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", bad.body);
    assert!(bad.text().contains("letters, digits, dots"), "{}", bad.body);
    let page = app
        .post_form(
            "/ui/fleet/connect",
            Some(&cookie),
            &form(&csrf, &[("name", "macmini")]),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let enroll = select_texts(&page, "#cmd-node-enroll");
    assert_eq!(enroll.len(), 1, "{}", page.body);
    assert!(
        enroll[0].starts_with("axl node enroll --code ") && enroll[0].contains("--name macmini"),
        "{enroll:?}"
    );
    assert_eq!(
        select_texts(&page, "#cmd-node-service"),
        ["axl service install --node"]
    );
    // The code is never shown again.
    let again = app.get("/ui/fleet", Some(&cookie)).await;
    assert!(select_texts(&again, "#cmd-node-enroll").is_empty());
}

#[tokio::test]
async fn run_on_fleet_queues_a_run_shows_it_and_cancels_it() {
    let app = app().await;
    let cookie = app.login().await;
    node(&app, "macmini", "ok").await;
    let task = github_task(&app, "Ship the fleet").await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, "#task-fleet button[type=submit]"),
        ["Run on fleet"]
    );
    assert!(
        page.attrs("#task-fleet button[disabled]", "type")
            .is_empty()
    );
    let csrf = csrf_of(&page);
    let queued = app
        .post_form(
            &format!("/ui/tasks/{}/fleet", task.id),
            Some(&cookie),
            &form(&csrf, &[("harness", "claude-code")]),
        )
        .await;
    assert_eq!(queued.status, StatusCode::SEE_OTHER, "{}", queued.body);
    let href = queued.location.unwrap();
    let run = app.get(&href, Some(&cookie)).await;
    assert_eq!(run.status, StatusCode::OK, "{}", run.body);
    let text = run.text();
    assert!(text.contains("Queued"), "{text}");
    assert!(text.contains("Ship the fleet"), "{text}");
    // Live: it refreshes itself.
    assert_eq!(run.attrs("#run-live", "hx-trigger"), ["every 5s"]);
    // The task page now says why it cannot queue another, and the board says it is queued.
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        page.text().contains("Already queued for the fleet."),
        "{}",
        page.body
    );
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(
        board.text().contains("Queued for the fleet"),
        "{}",
        board.body
    );
    // Cancel run, back to the run page.
    let cancelled = app
        .post_form(&format!("{href}/cancel"), Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(
        cancelled.status,
        StatusCode::SEE_OTHER,
        "{}",
        cancelled.body
    );
    let id = href.trim_start_matches("/ui/runs/").parse().unwrap();
    let run = app.state.store.fleet_run(id).await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Cancelled);
    let page = app.get(&href, Some(&cookie)).await;
    assert!(page.text().contains("Cancelled"), "{}", page.body);
    assert!(page.attrs("#run-live", "hx-trigger").is_empty());
}

#[tokio::test]
async fn a_local_project_task_says_why_it_cannot_run_on_the_fleet() {
    let app = app().await;
    let cookie = app.login().await;
    node(&app, "macmini", "ok").await;
    let a = app.agent("local/scratch", "mac", "claude-code").await;
    let task = app.task(&a, "Local only", None).await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        page.attrs("#task-fleet button[type=submit]", "disabled"),
        [""]
    );
    assert!(
        page.text().contains("Local projects cannot run on a fleet"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn needs_you_shows_a_failed_run_with_retry_and_a_node_to_sign_in() {
    let app = app().await;
    let cookie = app.login().await;
    let mini = node(&app, "macmini", "ok").await;
    node(&app, "buildbox", "needs_login").await;
    let task = github_task(&app, "Flaky build").await;
    let run = queue(&app, task.id).await;
    let claimed = app
        .state
        .store
        .fleet_claim(
            mini,
            &ClaimOffer {
                harnesses: vec!["claude-code".into()],
                token_id: TokenId::new(),
                token_hash: "x".repeat(64),
                now: app.clock.now(),
                max_running: None,
                held_autonomy: Vec::new(),
            },
        )
        .await
        .unwrap()
        .expect("claimed");
    assert_eq!(claimed.id, run.id);
    app.state
        .store
        .fleet_finish(
            run.id,
            claimed.lease_epoch,
            &RunFinish {
                exit_code: 1,
                summary: None,
                branch: None,
                head_sha: None,
                error: Some("harness exited".into()),
                log_tail: Some("last words".into()),
                auth_failed: false,
                now: app.clock.now(),
            },
        )
        .await
        .unwrap()
        .expect("finished");
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = page.text();
    assert!(text.contains("Fleet run failed"), "{text}");
    assert!(text.contains("Flaky build"), "{text}");
    assert!(
        text.contains("Sign in to Claude Code on buildbox"),
        "{text}"
    );
    assert!(text.contains("claude auth login"), "{text}");
    let retry = format!("/ui/runs/{}/retry", run.id);
    assert!(
        page.attrs("form", "action").contains(&retry),
        "{}",
        page.body
    );
    // Retry queues the task again; the failed card goes.
    let csrf = csrf_of(&page);
    let res = app
        .post_form(&retry, Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert!(!page.text().contains("Fleet run failed"), "{}", page.body);
    // The run page shows its outcome, error and the tail the node kept.
    let run_page = app
        .get(&format!("/ui/runs/{}", run.id), Some(&cookie))
        .await;
    let text = run_page.text();
    assert!(text.contains("Failed"), "{text}");
    assert!(text.contains("harness exited"), "{text}");
    assert!(text.contains("last words"), "{text}");
    assert_eq!(
        select_texts(&run_page, ".run-head button[type=submit]"),
        ["Retry"]
    );
    // Ended without a recorded outcome (settlement is apart): the page keeps refreshing.
    assert_eq!(run_page.attrs("#run-live", "hx-trigger"), ["every 5s"]);
    app.clock.advance(time::Duration::minutes(11));
    let later = app
        .get(&format!("/ui/runs/{}", run.id), Some(&cookie))
        .await;
    assert!(later.attrs("#run-live", "hx-trigger").is_empty());
}

#[tokio::test]
async fn drain_and_remove_a_node() {
    let app = app().await;
    let cookie = app.login().await;
    let id = node(&app, "macmini", "ok").await;
    let csrf = csrf_for(&app, &cookie).await;
    let res = app
        .post_form(
            &format!("/ui/fleet/nodes/{id}/drain"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    assert!(page.text().contains("Draining"), "{}", page.body);
    assert!(select_texts(&page, ".fleet-node button").contains(&"Undrain".to_string()));
    app.post_form(
        &format!("/ui/fleet/nodes/{id}/remove"),
        Some(&cookie),
        &form(&csrf, &[]),
    )
    .await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    assert!(!page.text().contains("macmini"), "{}", page.body);
}

#[tokio::test]
async fn a_run_still_waits_on_needs_you_after_the_last_node_is_removed() {
    let app = app().await;
    let cookie = app.login().await;
    let id = node(&app, "macmini", "ok").await;
    let task = github_task(&app, "Orphaned run").await;
    queue(&app, task.id).await;
    app.state
        .store
        .fleet_set_node_status(id, axle::store::NodeStatus::Removed, app.clock.now())
        .await
        .unwrap();
    app.clock.advance(time::Duration::minutes(15));
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let text = page.text();
    assert!(text.contains("Fleet run waiting"), "{text}");
    assert!(text.contains("No node is online"), "{text}");
}

#[tokio::test]
async fn a_run_queued_before_any_node_says_it_waits() {
    let app = app().await;
    let cookie = app.login().await;
    let task = github_task(&app, "Queued too early").await;
    queue(&app, task.id).await;
    app.clock.advance(time::Duration::minutes(15));
    let text = app.get("/ui/needs", Some(&cookie)).await.text();
    assert!(text.contains("Fleet run waiting"), "{text}");
    assert!(text.contains("No node is online"), "{text}");
}

#[tokio::test]
async fn the_fleet_page_shows_labels_the_executor_and_whose_rights_scripts_have() {
    let app = app().await;
    let cookie = app.login().await;
    labelled_node(&app, "buildbox", "ok", &["arm64", "executor:box"]).await;
    node(&app, "macmini", "ok").await;
    let task = github_task(&app, "Build on the box").await;
    let placement = axle::service::fleet::Placement {
        node: None,
        labels: vec!["arm64".into()],
        exact: false,
    };
    axle::http::fleet::service(&app.state)
        .request_run_placed(task.id, None, placement, "human")
        .await
        .unwrap();
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let chips = select_texts(&page, "[data-chip=node-label]");
    assert_eq!(chips, ["arm64", "executor:box"]);
    let mut executors = select_texts(&page, ".node-executor");
    executors.sort();
    assert_eq!(executors, ["Executor box", "Executor local"]);
    // Only the non-local node carries the sentence.
    assert_eq!(
        select_texts(&page, ".node-rights"),
        ["Its scripts run with the rights of the user who runs axl node."]
    );
    assert_eq!(select_texts(&page, ".run-selector"), ["Needs labels arm64"]);
}

#[tokio::test]
async fn run_on_fleet_takes_the_selector_from_the_form_or_the_project() {
    use axle::settings::SettingScope;
    let app = app().await;
    let cookie = app.login().await;
    node(&app, "macmini", "ok").await;
    let task = github_task(&app, "Needs a GPU").await;
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::Project(task.project_id),
        "fleet.labels",
        &serde_json::json!(["gpu"]),
    )
    .await
    .unwrap();
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(page.attrs("#fleet-labels", "placeholder"), ["gpu"]);
    let csrf = csrf_of(&page);
    let queue_form = |task: TaskId, fields: &'static [(&'static str, &'static str)]| {
        let (app, cookie, csrf) = (&app, &cookie, &csrf);
        async move {
            let res = app
                .post_form(
                    &format!("/ui/tasks/{task}/fleet"),
                    Some(cookie),
                    &form(csrf, fields),
                )
                .await;
            assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
            let id = res
                .location
                .unwrap()
                .trim_start_matches("/ui/runs/")
                .parse()
                .unwrap();
            app.state.store.fleet_run(id).await.unwrap().unwrap()
        }
    };
    // No form values: the project's labels.
    let from_project = queue_form(task.id, &[("harness", "claude-code")]).await;
    assert_eq!(from_project.require_labels, ["gpu"]);
    assert_eq!(from_project.require_node, None);
    // Form values win.
    let other = github_task(&app, "Runs on the mini").await;
    let from_form = queue_form(
        other.id,
        &[
            ("harness", "claude-code"),
            ("node", "macmini"),
            ("labels", "arm64, executor:docker"),
        ],
    )
    .await;
    assert_eq!(from_form.require_labels, ["arm64", "executor:docker"]);
    assert_eq!(from_form.require_node.as_deref(), Some("macmini"));
    // A bad selector is refused, not queued.
    let third = github_task(&app, "Bad selector").await;
    let bad = app
        .post_form(
            &format!("/ui/tasks/{}/fleet", third.id),
            Some(&cookie),
            &form(&csrf, &[("harness", "claude-code"), ("node", "mac;mini x")]),
        )
        .await;
    assert_ne!(bad.status, StatusCode::SEE_OTHER, "{}", bad.body);

    // No node carries gpu: the waiting reason names the selector.
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let waiting = select_texts(&page, ".run-waiting");
    assert!(
        waiting.contains(&"Waiting because: No node matches its selector (labels gpu)".to_string()),
        "{waiting:?}"
    );
    app.clock.advance(time::Duration::minutes(15));
    let needs = app.get("/ui/needs", Some(&cookie)).await.text();
    assert!(
        needs.contains("No node matches its selector (labels gpu)"),
        "{needs}"
    );
}

#[tokio::test]
async fn a_signed_out_node_on_a_vault_key_needs_no_sign_in() {
    let app = app_with(|config| config.secret_key = Some(test_key())).await;
    let cookie = app.login().await;
    let buildbox = node(&app, "buildbox", "needs_login").await;
    let task = github_task(&app, "Keyed build").await;
    queue(&app, task.id).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let waiting = select_texts(&page, ".run-waiting");
    assert!(
        waiting.contains(
            &"Waiting because: Claude Code needs sign-in or an API key on every node that offers it"
                .to_string()
        ),
        "{waiting:?}"
    );
    let needs = app.get("/ui/needs", Some(&cookie)).await.text();
    assert!(
        needs.contains("Sign in to Claude Code on buildbox"),
        "{needs}"
    );

    // A vault key bound to the node: it can take the run signed out.
    bind_key(&app, "keyed", Some(buildbox)).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let waiting = select_texts(&page, ".run-waiting");
    assert!(
        waiting.contains(&"Waiting because: Every node that offers it is busy".to_string()),
        "{waiting:?}"
    );
    let chips = select_texts(&page, ".node-harness");
    assert!(
        chips
            .iter()
            .any(|c| c.contains("API key") && !c.contains("Needs sign-in")),
        "{chips:?}"
    );
    let needs = app.get("/ui/needs", Some(&cookie)).await.text();
    assert!(
        !needs.contains("Sign in to Claude Code on buildbox"),
        "{needs}"
    );
}

/// An `AXL_SECRET_KEY` (32 bytes of 7).
fn test_key() -> axle::delivery::seal::SecretKey {
    axle::delivery::seal::SecretKey::from_base64("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=")
        .unwrap()
}

/// Stores an active Anthropic key `id` bound to Claude Code on `node` (any node when `None`).
async fn bind_key(app: &App, id: &str, node: Option<FleetNodeId>) {
    let now = app.clock.now();
    let store = &app.state.store;
    assert!(
        store
            .fleet_put_credential(
                &axle::store::FleetCredentialWrite {
                    id: id.into(),
                    provider: "anthropic".into(),
                    config_version: 1,
                    status: "active".into(),
                    config: serde_json::json!({}),
                    sealed: b"sealed-test-value".to_vec(),
                    key_id: "test-key".into(),
                    created_at: now,
                    expires_at: None,
                },
                "owner",
                now,
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .fleet_bind_credential(
                &axle::store::FleetCredentialBinding {
                    credential_id: id.into(),
                    harness: "claude-code".into(),
                    node_id: node,
                },
                "owner",
                now,
            )
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn without_a_secret_key_a_vault_key_still_needs_sign_in() {
    let app = app().await;
    let cookie = app.login().await;
    node(&app, "buildbox", "needs_login").await;
    bind_key(&app, "keyed", None).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let chips = select_texts(&page, ".node-harness");
    assert!(
        chips
            .iter()
            .any(|c| c.contains("Needs sign-in") && !c.contains("API key")),
        "{chips:?}"
    );
    let needs = app.get("/ui/needs", Some(&cookie)).await.text();
    assert!(
        needs.contains("Sign in to Claude Code on buildbox"),
        "{needs}"
    );
}

#[tokio::test]
async fn a_key_bound_to_another_node_is_named_on_the_card() {
    let app = app_with(|config| config.secret_key = Some(test_key())).await;
    let cookie = app.login().await;
    node(&app, "buildbox", "needs_login").await;
    let other = node(&app, "studio", "ok").await;
    bind_key(&app, "keyed", Some(other)).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let chips = select_texts(&page, ".node-harness");
    assert!(
        chips
            .iter()
            .any(|c| c.contains("Needs sign-in") && c.contains("API key bound to another node")),
        "{chips:?}"
    );
}

#[tokio::test]
async fn a_k8s_node_asks_to_bind_an_api_key_not_to_sign_in() {
    let app = app_with(|config| config.secret_key = Some(test_key())).await;
    let cookie = app.login().await;
    let kube = labelled_node(&app, "kube", "needs_login", &["executor:k8s"]).await;
    let task = github_task(&app, "Pod build").await;
    queue(&app, task.id).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let chips = select_texts(&page, ".node-harness");
    assert!(
        chips
            .iter()
            .any(|c| c.contains("Bind an API key") && !c.contains("Needs sign-in")),
        "{chips:?}"
    );
    assert!(
        page.attrs(".node-harness a", "href")
            .contains(&"#fleet-credentials".to_string()),
        "{}",
        page.body
    );
    let waiting = select_texts(&page, ".run-waiting");
    assert!(
        waiting.contains(
            &"Waiting because: Claude Code needs an API key on every node that offers it: Bind \
              an API key to it in Provider API credentials on the Fleet page"
                .to_string()
        ),
        "{waiting:?}"
    );
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    let text = needs.text();
    assert!(
        text.contains("Bind an API key for Claude Code on kube"),
        "{text}"
    );
    assert!(!text.contains("Sign in to Claude Code on kube"), "{text}");
    assert!(!text.contains("claude auth login"), "{text}");
    assert!(
        needs
            .attrs("a", "href")
            .contains(&"/ui/fleet#fleet-credentials".to_string()),
        "{}",
        needs.body
    );

    // With a key bound to it: the API key chip and no card.
    bind_key(&app, "kube-key", Some(kube)).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let chips = select_texts(&page, ".node-harness");
    assert!(
        chips
            .iter()
            .any(|c| c.contains("API key") && !c.contains("Bind an API key")),
        "{chips:?}"
    );
    let needs = app.get("/ui/needs", Some(&cookie)).await.text();
    assert!(!needs.contains("Bind an API key"), "{needs}");
}

#[tokio::test]
async fn a_signed_out_docker_node_still_asks_to_sign_in() {
    let app = app_with(|config| config.secret_key = Some(test_key())).await;
    let cookie = app.login().await;
    labelled_node(&app, "dock", "needs_login", &["executor:docker"]).await;
    let task = github_task(&app, "Container build").await;
    queue(&app, task.id).await;
    let page = app.get("/ui/fleet", Some(&cookie)).await;
    let chips = select_texts(&page, ".node-harness");
    assert!(
        chips
            .iter()
            .any(|c| c.contains("Needs sign-in") && !c.contains("Bind an API key")),
        "{chips:?}"
    );
    let waiting = select_texts(&page, ".run-waiting");
    assert!(
        waiting.contains(
            &"Waiting because: Claude Code needs sign-in or an API key on every node that offers it"
                .to_string()
        ),
        "{waiting:?}"
    );
    let needs = app.get("/ui/needs", Some(&cookie)).await.text();
    assert!(needs.contains("Sign in to Claude Code on dock"), "{needs}");
    assert!(!needs.contains("Bind an API key"), "{needs}");
}
