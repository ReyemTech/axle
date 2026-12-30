//! `axl worktree cleanup preview|run` end to end: the binary in a temp repository of the
//! project `github.com/acme/app`, against a live server holding the tasks' evidence.

use crate::common;

use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use axle::clock::{Clock, SystemClock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{PrState, SessionId, TaskId, short_id};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, WorkspaceInput};
use serde_json::json;

const AXL: &str = env!("CARGO_BIN_EXE_axl");
const PROJECT: &str = "github.com/acme/app";

struct Fx {
    root: PathBuf,
    state: AppState,
    token: String,
    session: SessionId,
    server: String,
    _db: common::TempDb,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fx {
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }
    fn repo(&self) -> PathBuf {
        self.root.join("repo")
    }
    fn wt(&self, name: &str) -> PathBuf {
        self.repo().join(".worktrees").join(name)
    }
}

/// `cmd` with only PATH from this process, git isolated from the user's config, and this
/// fixture's HOME, token and host.
fn isolated<'a>(cmd: &'a mut Command, fx: &Fx, dir: &Path) -> &'a mut Command {
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home())
        .env("AXL_TOKEN", &fx.token)
        .env("AXL_HOST", "mac")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        // Old commits, so only the task and the metadata decide idleness.
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
}

fn git(fx: &Fx, dir: &Path, args: &[&str]) -> String {
    let out = isolated(&mut Command::new("git"), fx, dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `axl worktree cleanup <mode>` in the main checkout, off the runtime the server runs on.
async fn cleanup(fx: &Fx, mode: &str) -> Output {
    let mut cmd = Command::new(AXL);
    isolated(&mut cmd, fx, &fx.repo()).args(["worktree", "cleanup", mode]);
    tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap()
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

/// A live server at `clock`'s time with the project and one session on host `mac`, and its
/// repository: `main` with one commit, `.env` copied into and `node_modules` shared with
/// new worktrees.
async fn setup(clock: Arc<dyn Clock>) -> Fx {
    let (store, db) = common::sqlite_store().await;
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock, config);
    let token = state.auth.create("cleanup").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
    let session = SessionId::new();
    let res = reqwest::Client::new()
        .post(format!("{server}/v1/register"))
        .bearer_auth(&token)
        .json(&json!({"session_id": session, "host": "mac", "harness": "claude-code", "project_key": PROJECT}))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());

    let root = std::env::temp_dir().join(format!("axl-wtc-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(root.join("repo")).unwrap();
    std::fs::create_dir_all(root.join("home")).unwrap();
    let fx = Fx {
        root: root.canonicalize().unwrap(),
        state,
        token,
        session,
        server,
        _db: db,
    };
    common::bridge_config(&fx.home(), &fx.server);
    let repo = fx.repo();
    git(&fx, &repo, &["init", "-q", "-b", "main"]);
    git(
        &fx,
        &repo,
        &["remote", "add", "origin", "https://github.com/acme/app.git"],
    );
    write(
        &repo.join(".gitignore"),
        ".env\n*.log\nnode_modules\n.worktrees\nsecrets/\n",
    );
    write(&repo.join(".worktreeinclude"), ".env\nsecrets/key\n");
    write(
        &repo.join(".axle/config.toml"),
        "version = 1\n[worktree]\nshared_dirs = [\"node_modules\"]\n",
    );
    write(&repo.join("tracked.txt"), "committed\n");
    git(&fx, &repo, &["add", "-A"]);
    git(&fx, &repo, &["commit", "-qm", "one"]);
    write(&repo.join(".env"), "SECRET=1\n");
    // A copy inside a wholly ignored directory: git status reports only `secrets/`.
    write(&repo.join("secrets/key"), "k\n");
    write(&repo.join("node_modules/pkg/index.js"), "x\n");
    fx
}

async fn me(fx: &Fx) -> Resolved {
    IdentityService::load(&*fx.state.store, fx.session)
        .await
        .unwrap()
        .unwrap()
}

/// A task the session claims.
async fn task(fx: &Fx, title: &str) -> TaskId {
    let project = fx
        .state
        .store
        .get_project_by_key(PROJECT)
        .await
        .unwrap()
        .unwrap();
    let t = fx
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project.id,
                title: title.into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    fx.state.tasks.claim(&me(fx).await, t.id).await.unwrap();
    t.id
}

async fn workspace(fx: &Fx, id: TaskId, path: &Path, branch: &str) {
    let ws = WorkspaceInput::new(path.to_str().unwrap(), Some(branch)).unwrap();
    fx.state
        .tasks
        .set_workspace(&me(fx).await, id, &ws)
        .await
        .unwrap();
}

async fn done(fx: &Fx, id: TaskId) {
    fx.state
        .tasks
        .complete(&me(fx).await, id, Completion::default())
        .await
        .unwrap();
}

async fn release(fx: &Fx, id: TaskId) {
    fx.state
        .tasks
        .release(&me(fx).await, id, None)
        .await
        .unwrap();
}

/// Links PR `n` of `acme/app` on `branch` at `sha` to the task.
async fn pr(fx: &Fx, id: TaskId, n: i64, branch: &str, sha: &str, state: PrState) {
    pr_in(fx, id, "acme/app", n, branch, sha, state).await;
}

/// Links PR `n` of `repo` on `branch` at `sha` to the task.
async fn pr_in(fx: &Fx, id: TaskId, repo: &str, n: i64, branch: &str, sha: &str, state: PrState) {
    fx.state
        .delivery
        .link_pr(
            Caller::Human,
            id,
            &format!("https://github.com/{repo}/pull/{n}"),
        )
        .await
        .unwrap();
    let now = fx.state.clock.now();
    fx.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: repo.into(),
                number: n,
                state,
                title: "x".into(),
                head_ref: branch.into(),
                head_sha: sha.into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: (state == PrState::Merged).then_some(now),
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            now,
        )
        .await
        .unwrap();
}

/// `axl worktree add <short>`: a managed worktree on branch `<short>`.
fn managed(fx: &Fx, id: TaskId) -> PathBuf {
    let short = short_id(id);
    let out = isolated(&mut Command::new(AXL), fx, &fx.repo())
        .args(["worktree", "add", &short])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    fx.wt(&short)
}

/// `axl worktree add <short> --branch <branch> --path <path>`: another managed worktree of
/// the task.
fn managed_on(fx: &Fx, id: TaskId, branch: &str) -> PathBuf {
    let path = fx.wt(branch);
    let out = isolated(&mut Command::new(AXL), fx, &fx.repo())
        .args([
            "worktree",
            "add",
            &short_id(id),
            "--branch",
            branch,
            "--path",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    path
}

/// A plain `git worktree add -b <branch>`.
fn legacy(fx: &Fx, branch: &str) -> PathBuf {
    let path = fx.root.join(branch);
    git(
        fx,
        &fx.repo(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            path.to_str().unwrap(),
            "main",
        ],
    );
    path
}

fn worktrees(fx: &Fx) -> Vec<String> {
    git(fx, &fx.repo(), &["worktree", "list", "--porcelain"])
        .lines()
        .filter_map(|l| l.strip_prefix("worktree ").map(str::to_string))
        .collect()
}

fn branches(fx: &Fx) -> String {
    git(
        fx,
        &fx.repo(),
        &["branch", "--format=%(refname:short) %(objectname)"],
    )
}

/// The output line about `path`.
fn line<'a>(out: &'a str, path: &Path) -> &'a str {
    let p = format!(" {} [", path.display());
    out.lines()
        .find(|l| l.contains(&p))
        .unwrap_or_else(|| panic!("no line for {}:\n{out}", path.display()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_preview_explains_every_decision_and_changes_nothing() {
    let fx = setup(Arc::new(SystemClock)).await;

    // Done and clean: removable, its unchanged `.env` copy and its link notwithstanding.
    let clean = task(&fx, "clean").await;
    let clean_wt = managed(&fx, clean);
    workspace(&fx, clean, &clean_wt, &short_id(clean)).await;
    done(&fx, clean).await;
    // Done, but with an unstaged change, an untracked file, a local-only ignored file, or an
    // edited copy.
    let mut dirty = Vec::new();
    for (name, file, body) in [
        ("unstaged", "tracked.txt", "edited\n"),
        ("untracked", "notes.txt", "mine\n"),
        ("ignored", "debug.log", "local\n"),
        ("edited copy", ".env", "SECRET=changed\n"),
        ("extra in ignored dir", "secrets/extra", "mine\n"),
    ] {
        let id = task(&fx, name).await;
        let wt = managed(&fx, id);
        workspace(&fx, id, &wt, &short_id(id)).await;
        done(&fx, id).await;
        write(&wt.join(file), body);
        dirty.push((wt, file));
    }
    // Done, but another task records its branch at another path on this host (no PR).
    let shared = task(&fx, "shared branch").await;
    let shared_wt = managed(&fx, shared);
    workspace(&fx, shared, &shared_wt, &short_id(shared)).await;
    done(&fx, shared).await;
    let rival = task(&fx, "rival").await;
    workspace(
        &fx,
        rival,
        Path::new("/elsewhere/checkout"),
        &short_id(shared),
    )
    .await;
    // Held with a live lease.
    let active = task(&fx, "active").await;
    let active_wt = managed(&fx, active);
    workspace(&fx, active, &active_wt, &short_id(active)).await;
    // Its task records this path on another branch.
    let moved = task(&fx, "moved").await;
    let moved_wt = managed(&fx, moved);
    workspace(&fx, moved, &moved_wt, "elsewhere").await;
    done(&fx, moved).await;
    // Its task records another path and another branch on this host.
    let far = task(&fx, "far").await;
    let far_wt = managed(&fx, far);
    workspace(&fx, far, Path::new("/elsewhere/far"), "far-branch").await;
    done(&fx, far).await;
    // Legacy, exactly named by a done task's workspace: removable.
    let old = task(&fx, "legacy").await;
    let old_wt = legacy(&fx, "legacy-one");
    workspace(&fx, old, &old_wt, "legacy-one").await;
    done(&fx, old).await;
    // Legacy, named by two tasks.
    let twice_wt = legacy(&fx, "legacy-two");
    for title in ["a", "b"] {
        let id = task(&fx, title).await;
        workspace(&fx, id, &twice_wt, "legacy-two").await;
        done(&fx, id).await;
    }
    // Legacy, named by nothing.
    let unknown_wt = legacy(&fx, "scratch");
    // Managed, but its task is not on this server.
    let out = isolated(&mut Command::new(AXL), &fx, &fx.repo())
        .args(["worktree", "add", "axl-deadbeef"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let missing_wt = fx.wt("axl-deadbeef");

    let (before_wts, before_branches) = (worktrees(&fx), branches(&fx));
    let out = cleanup(&fx, "preview").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    assert!(
        o.starts_with("axl worktree cleanup preview: nothing is changed\n"),
        "{o}"
    );
    assert!(
        line(&o, &fx.repo()).contains("keep") && o.contains("primary checkout"),
        "{o}"
    );
    let l = line(&o, &clean_wt);
    assert!(l.starts_with("remove") && l.contains("is done"), "{l}");
    assert!(
        o.contains(&format!(
            "branch {}: keep (no merged PR of acme/app has head branch {})",
            short_id(clean),
            short_id(clean)
        )),
        "{o}"
    );
    let reasons = [
        "uncommitted changes (tracked.txt)",
        "untracked file notes.txt",
        "local-only ignored file debug.log",
        "local-only ignored file .env",
        "local-only ignored file secrets/extra",
    ];
    for ((wt, _), why) in dirty.iter().zip(reasons) {
        let l = line(&o, wt);
        assert!(l.starts_with("keep") && l.contains(why), "{why}: {l}");
    }
    let l = line(&o, &shared_wt);
    assert!(
        l.starts_with("keep") && l.contains(&format!("ambiguous: task {}", short_id(rival))),
        "{l}"
    );
    let l = line(&o, &active_wt);
    assert!(l.starts_with("keep") && l.contains("live lease"), "{l}");
    let l = line(&o, &moved_wt);
    assert!(l.starts_with("keep") && l.contains("mismatch"), "{l}");
    let l = line(&o, &far_wt);
    assert!(l.starts_with("keep") && l.contains("mismatch"), "{l}");
    let l = line(&o, &old_wt);
    assert!(l.starts_with("remove") && l.contains(&short_id(old)), "{l}");
    let l = line(&o, &twice_wt);
    assert!(l.starts_with("keep") && l.contains("ambiguous"), "{l}");
    let l = line(&o, &unknown_wt);
    assert!(l.starts_with("keep") && l.contains("unknown"), "{l}");
    let l = line(&o, &missing_wt);
    assert!(
        l.starts_with("keep") && l.contains("no evidence for task axl-deadbeef"),
        "{l}"
    );
    // Every worktree got a line, and nothing changed.
    assert_eq!(
        o.lines()
            .filter(|l| l.starts_with("keep") || l.starts_with("remove"))
            .count(),
        before_wts.len(),
        "{o}"
    );
    assert_eq!(worktrees(&fx), before_wts);
    assert_eq!(branches(&fx), before_branches);
    for (wt, file) in &dirty {
        assert!(wt.join(file).exists());
    }
    assert!(clean_wt.join(".env").exists());
    assert_eq!(
        std::fs::read_to_string(clean_wt.join("secrets/key")).unwrap(),
        "k\n"
    );

    // With the server unreachable, everything is kept for want of evidence.
    common::bridge_config(&fx.home(), "http://127.0.0.1:9");
    let out = cleanup(&fx, "preview").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    let l = line(&o, &clean_wt);
    assert!(
        l.starts_with("keep") && l.contains("no evidence (axle server unreachable"),
        "{l}"
    );
    assert!(!o.lines().any(|l| l.starts_with("remove")), "{o}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_run_removes_only_safe_worktrees_and_verified_branches() {
    // The server's clock is 40 days back, so the tasks have been idle that long.
    let clock = Arc::new(TestClock::new(
        time::OffsetDateTime::now_utc() - time::Duration::days(40),
    ));
    let fx = setup(clock).await;
    write(
        &fx.repo().join(".axle/config.toml"),
        "version = 1\n[worktree]\nshared_dirs = [\"node_modules\"]\n[worktree.cleanup]\nidle_days = 30\n",
    );
    let head = git(&fx, &fx.repo(), &["rev-parse", "HEAD"]);

    // Done, its PR merged at exactly the branch's head: worktree and branch go.
    let merged = task(&fx, "merged").await;
    let merged_wt = managed(&fx, merged);
    let merged_b = short_id(merged);
    workspace(&fx, merged, &merged_wt, &merged_b).await;
    pr(&fx, merged, 1, &merged_b, &head, PrState::Merged).await;
    done(&fx, merged).await;
    // Done, merged, but the branch moved on after the PR's head: the branch stays.
    let ahead = task(&fx, "ahead").await;
    let ahead_wt = managed(&fx, ahead);
    let ahead_b = short_id(ahead);
    workspace(&fx, ahead, &ahead_wt, &ahead_b).await;
    pr(&fx, ahead, 2, &ahead_b, &head, PrState::Merged).await;
    done(&fx, ahead).await;
    git(
        &fx,
        &ahead_wt,
        &["commit", "-q", "--allow-empty", "-m", "later"],
    );
    let ahead_oid = git(&fx, &ahead_wt, &["rev-parse", "HEAD"]);
    // Done, its PR still open at the head: the branch stays.
    let open = task(&fx, "open").await;
    let open_wt = managed(&fx, open);
    let open_b = short_id(open);
    workspace(&fx, open, &open_wt, &open_b).await;
    done(&fx, open).await;
    pr(&fx, open, 3, &open_b, &head, PrState::Open).await;
    // Released 40 days ago, legacy: idle past 30 days, removed.
    let idle = task(&fx, "idle").await;
    let idle_wt = legacy(&fx, "idle-legacy");
    workspace(&fx, idle, &idle_wt, "idle-legacy").await;
    release(&fx, idle).await;
    // Released 40 days ago, but managed and made today: not idle yet.
    let fresh = task(&fx, "fresh").await;
    let fresh_wt = managed(&fx, fresh);
    workspace(&fx, fresh, &fresh_wt, &short_id(fresh)).await;
    release(&fx, fresh).await;
    // Done but dirty, and held: kept.
    let dirty = task(&fx, "dirty").await;
    let dirty_wt = managed(&fx, dirty);
    workspace(&fx, dirty, &dirty_wt, &short_id(dirty)).await;
    done(&fx, dirty).await;
    write(&dirty_wt.join("notes.txt"), "mine\n");
    let held = task(&fx, "held").await;
    let held_wt = managed(&fx, held);
    workspace(&fx, held, &held_wt, &short_id(held)).await;

    let out = cleanup(&fx, "run").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");

    let l = line(&o, &merged_wt);
    assert!(l.starts_with("removed") && l.contains("is done"), "{l}");
    assert!(!merged_wt.exists());
    assert!(
        o.contains(&format!("branch {merged_b}: deleted (was {head})")),
        "{o}"
    );
    assert_eq!(
        git(&fx, &fx.repo(), &["branch", "--list", &merged_b]),
        "",
        "{o}"
    );

    assert!(line(&o, &ahead_wt).starts_with("removed"), "{o}");
    assert!(!ahead_wt.exists());
    assert!(
        o.contains(&format!(
            "branch {ahead_b}: kept (its head {}",
            &ahead_oid[..12]
        )),
        "{o}"
    );
    assert_eq!(git(&fx, &fx.repo(), &["rev-parse", &ahead_b]), ahead_oid);

    assert!(line(&o, &open_wt).starts_with("removed"), "{o}");
    assert!(
        o.contains(&format!("branch {open_b}: kept (no merged PR of acme/app")),
        "{o}"
    );
    assert_eq!(git(&fx, &fx.repo(), &["rev-parse", &open_b]), head);

    let l = line(&o, &idle_wt);
    assert!(
        l.starts_with("removed") && l.contains("idle 40 days (over 30)"),
        "{l}"
    );
    assert!(!idle_wt.exists());
    assert!(o.contains("branch idle-legacy: kept (no merged PR"), "{o}");

    let l = line(&o, &fresh_wt);
    assert!(
        l.starts_with("kept") && l.contains("idle 0 of 30 days"),
        "{l}"
    );
    let l = line(&o, &dirty_wt);
    assert!(
        l.starts_with("kept") && l.contains("untracked file notes.txt"),
        "{l}"
    );
    let l = line(&o, &held_wt);
    assert!(l.starts_with("kept") && l.contains("live lease"), "{l}");
    for wt in [&fresh_wt, &dirty_wt, &held_wt] {
        assert!(wt.exists());
    }
    assert_eq!(
        std::fs::read_to_string(dirty_wt.join("notes.txt")).unwrap(),
        "mine\n"
    );
    // The shared directory behind the removed worktrees' links is intact.
    assert_eq!(
        std::fs::read_to_string(fx.repo().join("node_modules/pkg/index.js")).unwrap(),
        "x\n"
    );
    assert!(fx.repo().join(".env").exists());
    assert_eq!(worktrees(&fx).len(), 4, "main, fresh, dirty, held");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_ignores_a_merged_pr_of_another_repository() {
    // No idle_days: only a done task or a merged PR of acme/app frees a worktree.
    let fx = setup(Arc::new(SystemClock)).await;
    let head = git(&fx, &fx.repo(), &["rev-parse", "HEAD"]);
    // A registered project, so its PRs link.
    fx.state
        .store
        .upsert_project("github.com/acme/lib", "lib", fx.state.clock.now())
        .await
        .unwrap();

    // Released, its only merged PR on this branch is in acme/lib: no evidence, kept.
    let lib = task(&fx, "lib").await;
    let lib_wt = managed(&fx, lib);
    let lib_b = short_id(lib);
    workspace(&fx, lib, &lib_wt, &lib_b).await;
    pr_in(&fx, lib, "acme/lib", 1, &lib_b, &head, PrState::Merged).await;
    release(&fx, lib).await;
    // The control: released, merged in acme/app: removed with its branch.
    let app = task(&fx, "app").await;
    let app_wt = managed(&fx, app);
    let app_b = short_id(app);
    workspace(&fx, app, &app_wt, &app_b).await;
    pr(&fx, app, 2, &app_b, &head, PrState::Merged).await;
    release(&fx, app).await;
    // Done, its merged PR in acme/lib: the worktree goes, the branch stays.
    let fin = task(&fx, "done").await;
    let fin_wt = managed(&fx, fin);
    let fin_b = short_id(fin);
    workspace(&fx, fin, &fin_wt, &fin_b).await;
    pr_in(&fx, fin, "acme/lib", 3, &fin_b, &head, PrState::Merged).await;
    done(&fx, fin).await;

    let out = cleanup(&fx, "run").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");

    let l = line(&o, &lib_wt);
    assert!(
        l.starts_with("kept") && l.contains("idle cleanup is off"),
        "{l}"
    );
    assert!(lib_wt.exists());
    assert_eq!(git(&fx, &fx.repo(), &["rev-parse", &lib_b]), head);

    let l = line(&o, &app_wt);
    assert!(
        l.starts_with("removed") && l.contains(&format!("PR for {app_b} merged")),
        "{l}"
    );
    assert!(!app_wt.exists());
    assert!(
        o.contains(&format!("branch {app_b}: deleted (was {head})")),
        "{o}"
    );
    assert_eq!(git(&fx, &fx.repo(), &["branch", "--list", &app_b]), "");

    let l = line(&o, &fin_wt);
    assert!(l.starts_with("removed") && l.contains("is done"), "{l}");
    assert!(
        o.contains(&format!(
            "branch {fin_b}: kept (no merged PR of acme/app has head branch {fin_b})"
        )),
        "{o}"
    );
    assert_eq!(git(&fx, &fx.repo(), &["rev-parse", &fin_b]), head);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_keeps_a_branch_checked_out_in_another_worktree() {
    let fx = setup(Arc::new(SystemClock)).await;
    let head = git(&fx, &fx.repo(), &["rev-parse", "HEAD"]);

    // Done, merged at the branch head: removable, its branch deletable on the evidence alone.
    let id = task(&fx, "merged").await;
    let wt = managed(&fx, id);
    let b = short_id(id);
    workspace(&fx, id, &wt, &b).await;
    pr(&fx, id, 1, &b, &head, PrState::Merged).await;
    done(&fx, id).await;
    // A second, plain worktree with the same branch out.
    let other = fx.root.join("other");
    git(
        &fx,
        &fx.repo(),
        &["worktree", "add", "-q", "-f", other.to_str().unwrap(), &b],
    );

    let out = cleanup(&fx, "run").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    assert!(line(&o, &wt).starts_with("removed"), "{o}");
    assert!(!wt.exists());
    assert!(
        o.contains(&format!(
            "branch {b}: kept (checked out in another worktree)"
        )),
        "{o}"
    );
    assert_eq!(git(&fx, &fx.repo(), &["rev-parse", &b]), head);
    let l = line(&o, &other);
    assert!(l.starts_with("kept") && l.contains("unknown"), "{l}");
    assert!(other.exists());
}

/// A done task with stacked branches `<short>` and `<short>-2`, each in its own managed
/// worktree with a merged PR of acme/app at its head; the workspace records the first.
async fn stacked(fx: &Fx, head: &str) -> (TaskId, [(PathBuf, String); 2]) {
    let id = task(fx, "stacked").await;
    let b1 = short_id(id);
    let b2 = format!("{b1}-2");
    let wt1 = managed(fx, id);
    let wt2 = managed_on(fx, id, &b2);
    workspace(fx, id, &wt1, &b1).await;
    pr(fx, id, 1, &b1, head, PrState::Merged).await;
    pr(fx, id, 2, &b2, head, PrState::Merged).await;
    done(fx, id).await;
    (id, [(wt1, b1), (wt2, b2)])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_removes_every_pr_worktree_of_a_task() {
    let fx = setup(Arc::new(SystemClock)).await;
    let head = git(&fx, &fx.repo(), &["rev-parse", "HEAD"]);
    let (_, wts) = stacked(&fx, &head).await;

    let out = cleanup(&fx, "run").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    for (wt, b) in &wts {
        let l = line(&o, wt);
        assert!(l.starts_with("removed") && l.contains("is done"), "{l}");
        assert!(!wt.exists());
        assert!(
            o.contains(&format!("branch {b}: deleted (was {head})")),
            "{o}"
        );
        assert_eq!(git(&fx, &fx.repo(), &["branch", "--list", b]), "", "{o}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_keeps_a_second_worktree_without_a_pr() {
    let fx = setup(Arc::new(SystemClock)).await;
    let head = git(&fx, &fx.repo(), &["rev-parse", "HEAD"]);
    let (id, _) = stacked(&fx, &head).await;
    // A third worktree of the task, on a branch no PR names.
    let b3 = format!("{}-3", short_id(id));
    let wt3 = managed_on(&fx, id, &b3);

    let out = cleanup(&fx, "run").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    let l = line(&o, &wt3);
    assert!(l.starts_with("kept") && l.contains("mismatch: task"), "{l}");
    assert!(wt3.exists());
    assert_eq!(git(&fx, &fx.repo(), &["rev-parse", &b3]), head);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_run_keeps_a_branch_another_worktree_is_rebasing() {
    let fx = setup(Arc::new(SystemClock)).await;
    // `conflict` edits tracked.txt one way off main.
    git(&fx, &fx.repo(), &["branch", "conflict"]);
    let side = fx.root.join("side");
    git(
        &fx,
        &fx.repo(),
        &["worktree", "add", "-q", side.to_str().unwrap(), "conflict"],
    );
    write(&side.join("tracked.txt"), "theirs\n");
    git(&fx, &side, &["commit", "-qam", "theirs"]);
    git(
        &fx,
        &fx.repo(),
        &["worktree", "remove", side.to_str().unwrap()],
    );

    // Done, the branch edits tracked.txt the other way, its PR merged at that head.
    let id = task(&fx, "merged").await;
    let wt = managed(&fx, id);
    let b = short_id(id);
    write(&wt.join("tracked.txt"), "ours\n");
    git(&fx, &wt, &["commit", "-qam", "ours"]);
    let head = git(&fx, &wt, &["rev-parse", "HEAD"]);
    workspace(&fx, id, &wt, &b).await;
    pr(&fx, id, 1, &b, &head, PrState::Merged).await;
    done(&fx, id).await;
    // A second worktree stopped on a conflict mid-rebase of the branch: git lists it detached.
    let other = fx.root.join("other");
    git(
        &fx,
        &fx.repo(),
        &["worktree", "add", "-q", "-f", other.to_str().unwrap(), &b],
    );
    let out = isolated(&mut Command::new("git"), &fx, &other)
        .args(["rebase", "conflict"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "the rebase must stop: {}",
        text(&out)
    );
    assert!(
        git(&fx, &fx.repo(), &["worktree", "list", "--porcelain"]).contains("detached"),
        "the rebasing worktree is listed detached"
    );

    let out = cleanup(&fx, "run").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    assert!(line(&o, &wt).starts_with("removed"), "{o}");
    assert!(!wt.exists());
    assert!(
        o.contains(&format!(
            "branch {b}: kept (checked out in another worktree)"
        )),
        "{o}"
    );
    assert_eq!(
        git(&fx, &fx.repo(), &["rev-parse", &format!("refs/heads/{b}")]),
        head
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_preview_matches_run_for_a_branch_checked_out_elsewhere() {
    let fx = setup(Arc::new(SystemClock)).await;
    let head = git(&fx, &fx.repo(), &["rev-parse", "HEAD"]);
    let id = task(&fx, "merged").await;
    let wt = managed(&fx, id);
    let b = short_id(id);
    workspace(&fx, id, &wt, &b).await;
    pr(&fx, id, 1, &b, &head, PrState::Merged).await;
    done(&fx, id).await;
    let other = fx.root.join("other");
    git(
        &fx,
        &fx.repo(),
        &["worktree", "add", "-q", "-f", other.to_str().unwrap(), &b],
    );

    let out = cleanup(&fx, "preview").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    assert!(line(&o, &wt).starts_with("remove"), "{o}");
    assert!(
        o.contains(&format!(
            "branch {b}: keep (checked out in another worktree)"
        )),
        "{o}"
    );
    let out = cleanup(&fx, "run").await;
    let o = text(&out);
    assert!(out.status.success(), "{o}");
    assert!(
        o.contains(&format!(
            "branch {b}: kept (checked out in another worktree)"
        )),
        "{o}"
    );
    assert_eq!(git(&fx, &fx.repo(), &["rev-parse", &b]), head);
}
