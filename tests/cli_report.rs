//! `axl report released|deployed` against an in-process server: the agent-token path, the
//! signed webhook path, project detection and `--soft`.

#[allow(unused_macros)]
mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axle::bridge::project::Env;
use axle::cli::report::{ReportArgs, ReportEnv, report};
use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::{DeliveryStage, Project, SessionId, SignalSource, Task};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask};
use axle::store::Store;
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const KEY: &str = "gitlab.example.com/acme/web";

struct Server {
    state: AppState,
    store: Arc<dyn Store>,
    base: String,
    token: String,
    owner: Resolved,
    project: Project,
    _db: common::TempDb,
}

async fn server() -> Server {
    let (store, db) = common::sqlite_store().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let public = base.clone();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_PUBLIC_URL" => Some(public.clone()),
        "AXL_SECRET_KEY" => Some("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".into()),
        _ => None,
    })
    .unwrap();
    let clock = Arc::new(TestClock::new(T0));
    let state = AppState::new(store.clone(), clock.clone(), config);
    let (tok_id, token) = state.auth.create("ci").await.unwrap();
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some(KEY.into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: tok_id,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    state
        .delivery
        .set_stages(&project, DeliveryStage::ALL.to_vec())
        .await
        .unwrap();
    tokio::spawn(axle::http::serve(
        listener,
        state.clone(),
        std::future::pending(),
    ));
    Server {
        state,
        store,
        base,
        token,
        owner,
        project,
        _db: db,
    }
}

impl Server {
    async fn delivering(&self, n: u32) -> Task {
        let t = self
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.state.tasks.claim(&self.owner, t.id).await.unwrap();
        self.state
            .delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://{KEY}/-/merge_requests/{n}"),
            )
            .await
            .unwrap();
        self.state
            .tasks
            .complete(
                &self.owner,
                t.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        t
    }

    async fn stage(&self, t: &Task) -> Option<DeliveryStage> {
        self.store
            .get_task(t.id)
            .await
            .unwrap()
            .unwrap()
            .delivery_stage
    }
}

struct Run {
    code: u8,
    out: String,
    err: String,
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("axl-report-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn run(args: ReportArgs, vars: &[(&str, &str)], cwd: &Path) -> Run {
    let env = ReportEnv {
        vars: Env::from_pairs(vars.iter().map(|(k, v)| (k.to_string(), v.to_string()))),
        cwd: cwd.to_path_buf(),
        home: temp_dir(),
        host: "mac".into(),
        now: T0,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = report(args, &env, &mut out, &mut err).await;
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn released(version: &str, tasks: Vec<String>, project: Option<&str>) -> ReportArgs {
    ReportArgs::Released {
        version: version.into(),
        sha: None,
        url: None,
        tasks,
        project: project.map(str::to_string),
        soft: false,
    }
}

#[tokio::test]
async fn report_released_with_token() {
    let s = server().await;
    let t = s.delivering(1).await;
    let cwd = temp_dir();
    let r = run(
        released("v1.4.2", vec![axle::domain::short_id(t.id)], Some(KEY)),
        &[("AXL_SERVER_URL", &s.base), ("AXL_TOKEN", &s.token)],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "released v1.4.2: 1 tasks moved to Released\n");
    assert_eq!(s.stage(&t).await, Some(DeliveryStage::Released));
    // A deploy names its environment and version.
    let r = run(
        ReportArgs::Deployed {
            environment: "production".into(),
            version: "v1.4.2".into(),
            url: Some("https://ci.example.com/run/3".into()),
            project: Some(KEY.into()),
            soft: false,
        },
        &[("AXL_SERVER_URL", &s.base), ("AXL_TOKEN", &s.token)],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "deployed production v1.4.2: 1 tasks moved to Deployed\n"
    );
    // A refused field is the server's message, exit 1.
    let r = run(
        released("v1 4", vec![], Some(KEY)),
        &[("AXL_SERVER_URL", &s.base), ("AXL_TOKEN", &s.token)],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("version must be"), "{}", r.err);
}

#[tokio::test]
async fn report_signs_correctly() {
    let s = server().await;
    let t = s.delivering(1).await;
    let (url, secret) = s.state.delivery.create_hook(&s.project).await.unwrap();
    let cwd = temp_dir();
    let r = run(
        released("v2.0.0", vec![t.id.to_string()], None),
        &[("AXL_DELIVERY_URL", &url), ("AXL_DELIVERY_SECRET", &secret)],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "released v2.0.0: 1 tasks moved to Released\n");
    let log = s.store.recent_signals(s.project.id, 1).await.unwrap();
    assert_eq!(log[0].source, SignalSource::Webhook);
    // Each report is its own delivery.
    assert!(log[0].delivery_id.is_some());
    // A wrong secret is refused.
    let r = run(
        released("v2.0.1", vec![], None),
        &[
            ("AXL_DELIVERY_URL", &url),
            ("AXL_DELIVERY_SECRET", "axd_wrong"),
        ],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("signature"), "{}", r.err);
}

#[tokio::test]
async fn half_signed_env_is_error() {
    let cwd = temp_dir();
    let r = run(
        released("v1", vec![], Some(KEY)),
        &[(
            "AXL_DELIVERY_URL",
            "https://axle.example.com/hooks/delivery/x",
        )],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("AXL_DELIVERY_SECRET"), "{}", r.err);
    let r = run(
        released("v1", vec![], Some(KEY)),
        &[("AXL_DELIVERY_SECRET", "axd_x")],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("AXL_DELIVERY_URL"), "{}", r.err);
}

#[tokio::test]
async fn soft_is_fail_open() {
    // Nothing listens on this port.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let down = format!("http://127.0.0.1:{port}");
    let cwd = temp_dir();
    let vars = [("AXL_SERVER_URL", down.as_str()), ("AXL_TOKEN", "axl_x")];
    let mut args = released("v1", vec![], Some(KEY));
    let r = run(args.clone(), &vars, &cwd).await;
    assert_eq!(r.code, 1);
    assert!(!r.err.is_empty());
    if let ReportArgs::Released { soft, .. } = &mut args {
        *soft = true;
    }
    let started = std::time::Instant::now();
    let r = run(args, &vars, &cwd).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(11));
    assert_eq!(r.code, 0);
    assert_eq!(r.out, "");
    assert_eq!(r.err.lines().count(), 1, "{}", r.err);
    assert!(
        r.err
            .starts_with("axl: report failed (ignored with --soft): "),
        "{}",
        r.err
    );
    // A half-set webhook environment is an error --soft ignores too.
    let r = run(
        ReportArgs::Deployed {
            environment: "production".into(),
            version: "v1".into(),
            url: None,
            project: Some(KEY.into()),
            soft: true,
        },
        &[("AXL_DELIVERY_URL", "https://x.example.com/hooks/delivery/y")],
        &cwd,
    )
    .await;
    assert_eq!(r.code, 0);
    assert_eq!(r.err.lines().count(), 1);
}

#[tokio::test]
async fn project_from_flag_and_origin() {
    let s = server().await;
    let t = s.delivering(1).await;
    // A checkout whose origin is the project's repository.
    let repo = temp_dir();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://gitlab.example.com/acme/web.git",
    ]);
    let vars = [
        ("AXL_SERVER_URL", s.base.as_str()),
        ("AXL_TOKEN", s.token.as_str()),
    ];
    let r = run(released("v3", vec![t.id.to_string()], None), &vars, &repo).await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "released v3: 1 tasks moved to Released\n");
    // `--project` wins over the checkout.
    let r = run(
        released("v4", vec![], Some("github.com/no/such")),
        &vars,
        &repo,
    )
    .await;
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("unknown project github.com/no/such"),
        "{}",
        r.err
    );
    // `AXL_PROJECT` names it too.
    let elsewhere = temp_dir();
    let mut with_pin = vars.to_vec();
    with_pin.push(("AXL_PROJECT", KEY));
    let r = run(released("v5", vec![], None), &with_pin, &elsewhere).await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "released v5: 0 tasks moved (unmatched)\n");
}
