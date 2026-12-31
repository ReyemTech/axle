//! `axl reviewer --once` against a fake `/v1/review-jobs` server and a fake `codex`: the job
//! is reviewed in a temporary worktree of the local checkout, the findings are posted with
//! the job's lease token, and the worktree is gone afterwards.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axle::cli::reviewer::{ReviewerArgs, ReviewerEnv, run};
use axum::extract::{Path as UrlPath, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

#[derive(Default)]
struct Fake {
    job: Option<Value>,
    calls: Vec<(String, Value)>,
}

type Shared = Arc<Mutex<Fake>>;

async fn claim(State(s): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let mut f = s.lock().unwrap();
    f.calls.push(("claim".into(), body));
    Json(json!({ "job": f.job.take() }))
}

async fn release(
    State(s): State<Shared>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    s.lock()
        .unwrap()
        .calls
        .push((format!("release {id}"), body));
    Json(json!({"released": true}))
}

async fn renew(
    State(s): State<Shared>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    s.lock().unwrap().calls.push((format!("renew {id}"), body));
    Json(json!({ "lease_until": "2026-12-29T10:10:00Z" }))
}

async fn receipt(
    State(s): State<Shared>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    s.lock()
        .unwrap()
        .calls
        .push((format!("receipt {id}"), body));
    Json(json!({ "receipt_id": "r1", "clean": false, "blocking": 1 }))
}

async fn server(job: Option<Value>) -> (String, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Fake { job, calls: vec![] }));
    let app = Router::new()
        .route("/v1/review-jobs/claim", post(claim))
        .route("/v1/review-jobs/{id}/renew", post(renew))
        .route("/v1/review-jobs/{id}/release", post(release))
        .route("/v1/review-jobs/{id}/receipt", post(receipt))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, shared)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A checkout of acme/web with a base commit and a head commit; (base, head).
fn repo(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(
        dir,
        &["remote", "add", "origin", "https://github.com/Acme/web.git"],
    );
    std::fs::write(dir.join("README.md"), "web\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "base"]);
    let base = git(dir, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\n\nfn b() {}\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "head"]);
    let head = git(dir, &["rev-parse", "HEAD"]);
    // The user's checkout sits on the base; the review must not move it.
    git(dir, &["checkout", "-q", &base]);
    (base, head)
}

const CODEX: &str = r#"#!/bin/sh
here=$(dirname "$0")
if [ "$1" = "--version" ]; then echo "codex-cli 9.9.9"; exit 0; fi
echo "$@" > "$here/args"
pwd -P > "$here/cwd"
test -f src/a.rs && echo yes > "$here/saw_head"
sleep 0.5
cat <<EOF
The change has one problem.

Full review comments:

- [P1] Check the input before use — $(pwd -P)/src/a.rs:3-4
  b() runs on unchecked input.
EOF
"#;

fn env(home: &Path, base: &str, bin: &Path, scratch: &Path) -> ReviewerEnv {
    ReviewerEnv {
        home: home.to_path_buf(),
        server_url: Some(base.to_string()),
        token: Some("axl_test".into()),
        host: "reviewer-mac".into(),
        codex: bin.join("codex"),
        claude: bin.join("claude"),
        scratch: scratch.to_path_buf(),
        cwd: None,
        review_timeout: Duration::from_secs(60),
        renew_every: Duration::from_millis(100),
    }
}

#[tokio::test]
async fn reviews_one_job_and_posts_its_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let checkout = tmp.path().join("web");
    let (base_sha, head_sha) = repo(&checkout);
    let bin = tmp.path().join("bin");
    common::fake_bin::fake_bin(&bin, "codex", CODEX);
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let id = "0194d000-0000-7000-8000-000000000001";
    let lease = "0194d000-0000-7000-8000-0000000000aa";
    let (url, shared) = server(Some(json!({
        "id": id, "task_id": "t", "repo": "acme/web", "number": 7,
        "head_sha": head_sha, "base_sha": base_sha, "base_ref": "main",
        "reviewer": "codex", "attempts": 1, "lease_token": lease,
        "lease_until": "2026-12-29T10:10:00Z"
    })))
    .await;
    let args = ReviewerArgs {
        once: true,
        repos: vec![checkout.clone()],
        reviewer: None,
    };
    let code = run(&args, &env(&tmp.path().join("home"), &url, &bin, &scratch)).await;
    assert_eq!(code, 0);

    let calls = shared.lock().unwrap().calls.clone();
    let (_, body) = calls
        .iter()
        .find(|(k, _)| k == &format!("receipt {id}"))
        .expect("a receipt was posted");
    assert_eq!(
        body,
        &json!({
            "lease_token": lease,
            "reviewer_version": "codex-cli 9.9.9",
            "host": "reviewer-mac",
            "findings": [{
                "severity": "P1",
                "title": "Check the input before use",
                "body": "b() runs on unchecked input.",
                "path": "src/a.rs",
                "line": 3
            }]
        })
    );
    assert!(
        calls
            .iter()
            .any(|(k, b)| k == &format!("renew {id}") && b["lease_token"] == lease),
        "the lease was renewed while the review ran: {calls:?}"
    );

    let args_seen = std::fs::read_to_string(bin.join("args")).unwrap();
    assert_eq!(args_seen.trim(), format!("review --base {base_sha}"));
    assert!(bin.join("saw_head").exists(), "codex ran on the head");
    let cwd = PathBuf::from(std::fs::read_to_string(bin.join("cwd")).unwrap().trim());
    assert!(
        cwd.ends_with(format!("axl-review-{id}-{}", std::process::id())),
        "{}",
        cwd.display()
    );
    assert!(!cwd.exists(), "the temporary worktree is removed");
    assert_eq!(
        git(&checkout, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        1
    );
    // The user's checkout is where it was, untouched.
    assert_eq!(git(&checkout, &["rev-parse", "HEAD"]), base_sha);
    assert_eq!(git(&checkout, &["status", "--porcelain"]), "");
}

#[tokio::test]
async fn once_without_a_job_exits_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let (url, shared) = server(None).await;
    let code = run(
        &ReviewerArgs {
            once: true,
            ..ReviewerArgs::default()
        },
        &env(&tmp.path().join("home"), &url, tmp.path(), tmp.path()),
    )
    .await;
    assert_eq!(code, 0);
    let calls = shared.lock().unwrap().calls.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, "claim");
}

#[tokio::test]
async fn a_job_without_a_local_checkout_is_released() {
    let tmp = tempfile::tempdir().unwrap();
    let (url, shared) = server(Some(json!({
        "id": "0194d000-0000-7000-8000-000000000002", "repo": "acme/elsewhere", "number": 1,
        "head_sha": "a".repeat(40), "base_sha": "b".repeat(40), "base_ref": "main",
        "reviewer": "codex", "lease_token": "0194d000-0000-7000-8000-0000000000bb"
    })))
    .await;
    let code = run(
        &ReviewerArgs {
            once: true,
            ..ReviewerArgs::default()
        },
        &env(&tmp.path().join("home"), &url, tmp.path(), tmp.path()),
    )
    .await;
    assert_eq!(code, 1);
    let calls = shared.lock().unwrap().calls.clone();
    // Not runnable here: straight back to the queue under its lease, no receipt.
    assert_eq!(
        calls,
        vec![
            ("claim".to_string(), json!({"reviewer": null, "skip": []})),
            (
                "release 0194d000-0000-7000-8000-000000000002".to_string(),
                json!({"lease_token": "0194d000-0000-7000-8000-0000000000bb"})
            ),
        ]
    );
}

#[tokio::test]
async fn a_job_for_another_reviewer_is_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let checkout = tmp.path().join("web");
    let (base_sha, head_sha) = repo(&checkout);
    let bin = tmp.path().join("bin");
    common::fake_bin::fake_bin(&bin, "claude", CODEX);
    let (url, shared) = server(Some(json!({
        "id": "0194d000-0000-7000-8000-000000000003", "repo": "acme/web", "number": 7,
        "head_sha": head_sha, "base_sha": base_sha, "base_ref": "main",
        "reviewer": "codex", "lease_token": "0194d000-0000-7000-8000-0000000000cc"
    })))
    .await;
    let code = run(
        &ReviewerArgs {
            once: true,
            repos: vec![checkout.clone()],
            reviewer: Some(axle::shared::review::Reviewer::Claude),
        },
        &env(&tmp.path().join("home"), &url, &bin, tmp.path()),
    )
    .await;
    assert_eq!(code, 1);
    let calls = shared.lock().unwrap().calls.clone();
    // The claim asks for Claude jobs; a server older than that filter hands this one over
    // anyway, and it goes back to the queue unreviewed.
    let kinds: Vec<&str> = calls.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        kinds,
        ["claim", "release 0194d000-0000-7000-8000-000000000003"],
        "{calls:?}"
    );
    assert_eq!(calls[0].1["reviewer"], "claude");
    assert!(!bin.join("args").exists(), "claude never ran");
}

#[tokio::test]
async fn a_failed_review_is_not_released() {
    let tmp = tempfile::tempdir().unwrap();
    let checkout = tmp.path().join("web");
    let (base_sha, head_sha) = repo(&checkout);
    let bin = tmp.path().join("bin");
    common::fake_bin::fake_bin(
        &bin,
        "codex",
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"codex-cli 9.9.9\"; exit 0; fi\n\
         echo boom >&2\nexit 1\n",
    );
    let (url, shared) = server(Some(json!({
        "id": "0194d000-0000-7000-8000-000000000005", "repo": "acme/web", "number": 7,
        "head_sha": head_sha, "base_sha": base_sha, "base_ref": "main",
        "reviewer": "codex", "lease_token": "0194d000-0000-7000-8000-0000000000ee"
    })))
    .await;
    let code = run(
        &ReviewerArgs {
            once: true,
            repos: vec![checkout.clone()],
            reviewer: None,
        },
        &env(&tmp.path().join("home"), &url, &bin, tmp.path()),
    )
    .await;
    assert_eq!(code, 1);
    let calls = shared.lock().unwrap().calls.clone();
    // The attempt counts: the lease lapses instead of the job going straight back.
    assert!(
        calls.iter().all(|(k, _)| k == "claim"),
        "no receipt, no release: {calls:?}"
    );
}
