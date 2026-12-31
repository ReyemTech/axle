//! `axl bridge`: project resolution, and the real binary driven over stdio by an rmcp
//! client, both without a server (fail-open) and against an in-process server.

use crate::common;

use std::future::IntoFuture;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use axle::bridge::project::{
    Detected, Env, describe, detect, folder_hash, is_folder_hash, local_segment, normalize_origin,
    pin, resolve_project,
};
use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::{AppState, router};
use axle::mcp::AxleMcp;
use axle::store::{AccountKey, LimitReport, LimitSource, LimitWindow, Store};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

/// A temp directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("axle-bridge-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        // Canonical, so paths compare equal to what child processes see (/var vs /private/var).
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn normalize_variants() {
    for (url, want) in [
        (
            "git@github.com:Acme/Platform-Infra.git",
            Some("github.com/acme/platform-infra"),
        ),
        (
            "https://github.com/acme/platform-infra",
            Some("github.com/acme/platform-infra"),
        ),
        (
            "ssh://git@git.example.com:2222/team/sub/repo.git",
            Some("git.example.com/team/sub/repo"),
        ),
        ("https://gitlab.com/a/b/c", Some("gitlab.com/a/b/c")),
        ("not a url", None),
        // Extra shapes: credentials, trailing slash, no path, local paths.
        (
            "https://user:pw@GitHub.com:443/Acme/Platform-Infra.git/",
            Some("github.com/acme/platform-infra"),
        ),
        ("https://github.com/A/B.GIT", Some("github.com/a/b")),
        (
            "git@GitHub.com:Acme/Platform-Infra.Git",
            Some("github.com/acme/platform-infra"),
        ),
        ("https://github.com", None),
        ("file:///srv/repo.git", None),
        ("/srv/repo.git", None),
        ("", None),
    ] {
        assert_eq!(normalize_origin(url).as_deref(), want, "{url:?}");
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn resolution_order() {
    let root = TempDir::new();
    let repo = root.0.join("repo");
    let nested = repo.join("src").join("deep");
    std::fs::create_dir_all(&nested).unwrap();
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:Acme/Platform-Infra.git",
        ],
    );

    let none = Env::default();
    let env = Env::from_pairs([("AXL_PROJECT", "env/project")]);

    // git origin, from a nested directory
    assert_eq!(
        resolve_project(&nested, &none, "mac").as_deref(),
        Some("github.com/acme/platform-infra")
    );
    // nearest .axl beats git
    std::fs::write(
        repo.join(".axl"),
        "project = \"acme/platform-infra-file\"\ndisplay_name = \"Platform-Infra\"\n",
    )
    .unwrap();
    assert_eq!(
        resolve_project(&nested, &none, "mac").as_deref(),
        Some("acme/platform-infra-file")
    );
    std::fs::write(nested.join(".axl"), "project = \"nearest\"\n").unwrap();
    assert_eq!(
        resolve_project(&nested, &none, "mac").as_deref(),
        Some("nearest")
    );
    // env beats the file
    assert_eq!(
        resolve_project(&nested, &env, "mac").as_deref(),
        Some("env/project")
    );
    // a value outside the safe charset is no project, never an error
    let bad = Env::from_pairs([("AXL_PROJECT", "has spaces")]);
    assert_eq!(resolve_project(&nested, &bad, "mac"), None);

    // no git, no file: a local project for the folder
    let bare = root.0.join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    assert_eq!(
        resolve_project(&bare, &none, "mac").as_deref(),
        Some("local/mac/bare")
    );
}

#[test]
fn local_projects_for_folders_without_a_remote() {
    let root = TempDir::new();
    let none = Env::default();

    // No git at all: the working directory's name, and its hash.
    let plain = root.0.join("Axl SaaS");
    let deep = plain.join("notes");
    std::fs::create_dir_all(&deep).unwrap();
    let d = detect(&plain, &none, "Mac-Mini");
    assert_eq!(d.key.as_deref(), Some("local/mac-mini/axl-saas"));
    assert_eq!(d.folder, Some(folder_hash(&plain)));
    assert!(is_folder_hash(d.folder.as_deref().unwrap()));
    // Outside a repository, each directory is its own folder.
    assert_eq!(
        detect(&deep, &none, "mac").key.as_deref(),
        Some("local/mac/notes")
    );

    // A git repository without a remote: the top level's name, from any subdirectory.
    let repo = root.0.join("brainstorm");
    let sub = repo.join("docs").join("ideas");
    std::fs::create_dir_all(&sub).unwrap();
    git(&repo, &["init", "-q"]);
    let d = detect(&sub, &none, "mac");
    assert_eq!(d.key.as_deref(), Some("local/mac/brainstorm"));
    assert_eq!(d.folder, Some(folder_hash(&repo)));

    // The same repository with a remote: the git key, and still the folder's hash (which is
    // how the server finds the local project to offer for adoption).
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/axle-saas.git",
        ],
    );
    let d = detect(&sub, &none, "mac");
    assert_eq!(d.key.as_deref(), Some("github.com/acme/axle-saas"));
    assert_eq!(d.folder, Some(folder_hash(&repo)));

    // A pin wins over everything and sends no folder.
    std::fs::write(repo.join(".axl"), "project = \"pinned/key\"\n").unwrap();
    assert_eq!(
        detect(&sub, &none, "mac"),
        Detected {
            key: Some("pinned/key".into()),
            folder: None
        }
    );
    let env = Env::from_pairs([("AXL_PROJECT", "env/key")]);
    assert_eq!(detect(&plain, &env, "mac").folder, None);

    // Two same-named folders on one host get the same key from the bridge, but different
    // hashes; the server gives the second one a suffixed key.
    let a = root.0.join("a").join("web");
    let b = root.0.join("b").join("web");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let (da, db) = (detect(&a, &none, "mac"), detect(&b, &none, "mac"));
    assert_eq!(da.key, db.key);
    assert_ne!(da.folder, db.folder);
}

/// A repository with one empty commit (so it can be cloned and given worktrees).
fn repo_with_commit(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
}

/// `git clone <from> <to>` (a local path, so `to`'s origin is that path).
fn clone(from: &Path, to: &Path) {
    git(
        to.parent().unwrap(),
        &["clone", "-q", from.to_str().unwrap(), to.to_str().unwrap()],
    );
}

fn set_origin(dir: &Path, url: &str) {
    git(dir, &["remote", "remove", "origin"]);
    git(dir, &["remote", "add", "origin", url]);
}

#[test]
fn a_clone_of_a_local_checkout_resolves_to_its_origin() {
    let root = TempDir::new();
    let none = Env::default();
    let checkout = root.0.join("iac");
    repo_with_commit(&checkout);
    git(
        &checkout,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:ReyemTech/iac.git",
        ],
    );

    // A clone whose origin is the checkout's path: the checkout's GitHub key, and the
    // clone's own folder (so the server can offer to move a local project it made before).
    let repo = root.0.join("iac-axl-e5d35529-repo");
    clone(&checkout, &repo);
    let d = detect(&repo.join("."), &none, "macmini");
    assert_eq!(d.key.as_deref(), Some("github.com/reyemtech/iac"));
    assert_eq!(d.folder, Some(folder_hash(&repo)));
    let why = describe(&repo, &none, "macmini");
    assert!(
        why.contains(&format!("clone of {}", checkout.display()))
            && why.contains("→ github.com/reyemtech/iac"),
        "{why}"
    );

    // A worktree added from that clone shares its config: the same key, its own folder.
    let wt = root.0.join("iac-axl-fdf480ae-v2");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "v2", wt.to_str().unwrap()],
    );
    let sub = wt.join("deep");
    std::fs::create_dir_all(&sub).unwrap();
    let d = detect(&sub, &none, "macmini");
    assert_eq!(d.key.as_deref(), Some("github.com/reyemtech/iac"));
    assert_eq!(d.folder, Some(folder_hash(&wt)));

    // Two hops: a clone of the clone.
    let second = root.0.join("second");
    clone(&repo, &second);
    assert_eq!(
        resolve_project(&second, &none, "mac").as_deref(),
        Some("github.com/reyemtech/iac")
    );

    // A `file://` origin, and a relative one (from the repository's top level).
    set_origin(&second, &format!("file://{}", checkout.display()));
    assert_eq!(
        resolve_project(&second, &none, "mac").as_deref(),
        Some("github.com/reyemtech/iac")
    );
    set_origin(&second, &format!("file://localhost{}", checkout.display()));
    assert_eq!(
        resolve_project(&second, &none, "mac").as_deref(),
        Some("github.com/reyemtech/iac")
    );
    // A `file://` URL's path is percent-decoded: a checkout whose folder has a space.
    let spaced = root.0.join("source repo");
    clone(&checkout, &spaced);
    set_origin(&spaced, "git@github.com:ReyemTech/iac.git");
    let encoded = spaced.display().to_string().replace(' ', "%20");
    set_origin(&second, &format!("file://{encoded}"));
    assert_eq!(
        resolve_project(&second, &none, "mac").as_deref(),
        Some("github.com/reyemtech/iac")
    );
    // A literal `#` or `?` is part of the file name, not a URL fragment or query.
    for name in ["source#repo", "source?repo"] {
        let odd = root.0.join(name);
        clone(&checkout, &odd);
        set_origin(&odd, "git@github.com:ReyemTech/iac.git");
        set_origin(&second, &format!("file://{}", odd.display()));
        assert_eq!(
            resolve_project(&second, &none, "mac").as_deref(),
            Some("github.com/reyemtech/iac"),
            "{name}"
        );
    }
    // `localhostfoo` is another host, not this machine.
    set_origin(
        &second,
        &format!("file://localhostfoo{}", checkout.display()),
    );
    assert_eq!(
        resolve_project(&second, &none, "mac").as_deref(),
        Some("local/mac/second")
    );
    set_origin(&second, "../iac-axl-e5d35529-repo");
    assert_eq!(
        resolve_project(&second.join("."), &none, "mac").as_deref(),
        Some("github.com/reyemtech/iac")
    );

    // The pin still wins.
    std::fs::write(wt.join(".axl"), "project = \"pinned/key\"\n").unwrap();
    assert_eq!(
        resolve_project(&sub, &none, "mac").as_deref(),
        Some("pinned/key")
    );
}

#[test]
fn local_origins_that_lead_nowhere_stay_local() {
    let root = TempDir::new();
    let none = Env::default();

    // A clone of a repository without a remote.
    let plain = root.0.join("plain");
    repo_with_commit(&plain);
    let copy = root.0.join("copy");
    clone(&plain, &copy);
    let d = detect(&copy, &none, "mac");
    assert_eq!(d.key.as_deref(), Some("local/mac/copy"));
    assert_eq!(d.folder, Some(folder_hash(&copy)));
    assert!(describe(&copy, &none, "mac").contains("local project"));

    // Two repositories that are each other's origin.
    let a = root.0.join("a");
    let b = root.0.join("b");
    repo_with_commit(&a);
    clone(&a, &b);
    git(&a, &["remote", "add", "origin", b.to_str().unwrap()]);
    assert_eq!(
        resolve_project(&a, &none, "mac").as_deref(),
        Some("local/mac/a")
    );
    // A repository that is its own origin, through its `.git` directory.
    set_origin(&b, &format!("{}/.git", b.display()));
    assert_eq!(
        resolve_project(&b, &none, "mac").as_deref(),
        Some("local/mac/b")
    );

    // A chain longer than the hop limit (four local hops to the GitHub remote).
    let top = root.0.join("top");
    repo_with_commit(&top);
    git(
        &top,
        &["remote", "add", "origin", "https://github.com/acme/top.git"],
    );
    let mut prev = top;
    let mut chain = Vec::new();
    for name in ["h1", "h2", "h3", "h4"] {
        let next = root.0.join(name);
        clone(&prev, &next);
        chain.push(next.clone());
        prev = next;
    }
    assert_eq!(
        resolve_project(&chain[2], &none, "mac").as_deref(),
        Some("github.com/acme/top"),
        "three hops resolve"
    );
    assert_eq!(
        resolve_project(&chain[3], &none, "mac").as_deref(),
        Some("local/mac/h4"),
        "four hops do not"
    );

    // An origin path that is not a repository, or does not exist, or is a symlink loop.
    let notrepo = root.0.join("notrepo");
    std::fs::create_dir_all(&notrepo).unwrap();
    for url in [
        notrepo.display().to_string(),
        root.0.join("missing").display().to_string(),
    ] {
        set_origin(&copy, &url);
        assert_eq!(
            resolve_project(&copy, &none, "mac").as_deref(),
            Some("local/mac/copy"),
            "{url}"
        );
    }
    std::os::unix::fs::symlink(root.0.join("loop"), root.0.join("loop")).unwrap();
    set_origin(&copy, root.0.join("loop").to_str().unwrap());
    assert_eq!(
        resolve_project(&copy, &none, "mac").as_deref(),
        Some("local/mac/copy")
    );
}

#[test]
fn folder_names_normalise_like_keys() {
    for (raw, want) in [
        ("Axl SaaS", "axl-saas"),
        ("my_project.v2", "my_project.v2"),
        ("--weird!!name--", "weird-name"),
        ("Ünïcødé", "n-c-d"),
        ("...", "folder"),
        ("", "folder"),
        ("a   b", "a-b"),
    ] {
        assert_eq!(local_segment(raw, "folder"), want, "{raw:?}");
    }
    let long = "x".repeat(100);
    assert_eq!(local_segment(&long, "folder").len(), 64);
}

#[test]
fn pin_writes_and_updates_the_axl_file() {
    let root = TempDir::new();
    let repo = root.0.join("repo");
    let sub = repo.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    git(&repo, &["init", "-q"]);
    let none = Env::default();
    assert!(describe(&sub, &none, "mac").contains("local/mac/repo"));

    // Written at the git top level, from a subdirectory.
    let file = pin(&sub, "github.com/acme/web").unwrap();
    assert_eq!(file, repo.join(".axl"));
    assert_eq!(
        resolve_project(&sub, &none, "mac").as_deref(),
        Some("github.com/acme/web")
    );
    assert!(describe(&sub, &none, "mac").contains("pinned by"));

    // Updating keeps the rest of the file.
    std::fs::write(
        &file,
        "# keep me\nproject = \"old\"\ndisplay_name = \"Web\"\n",
    )
    .unwrap();
    pin(&sub, "github.com/acme/web2").unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("# keep me") && text.contains("display_name = \"Web\""));
    assert_eq!(
        resolve_project(&sub, &none, "mac").as_deref(),
        Some("github.com/acme/web2")
    );

    // Outside a repository: the working directory.
    let plain = root.0.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    assert_eq!(pin(&plain, "x/y").unwrap(), plain.join(".axl"));
    assert!(pin(&plain, "has spaces").is_err());
    assert!(pin(&plain, "  ").is_err());
}

// ---------------------------------------------------------------- the binary

type Client = RunningService<RoleClient, ClientConfig>;

struct Bridge {
    child: Child,
    client: Client,
}

/// Spawns `axl bridge --harness test-harness` in `cwd` with only `env` (plus PATH) set,
/// and connects an MCP client to its stdio.
async fn spawn_bridge(cwd: &Path, env: &[(&str, &str)]) -> Bridge {
    spawn_bridge_as("test-harness", cwd, env).await
}

/// `spawn_bridge` for `axl bridge --harness <harness>`.
async fn spawn_bridge_as(harness: &str, cwd: &Path, env: &[(&str, &str)]) -> Bridge {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axl"));
    cmd.args(["bridge", "--harness", harness])
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        // Never the machine's own OpenCode: its wake stays off in these tests.
        .env("AXL_OPENCODE_BIN", "/nonexistent/opencode")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    connect(cmd).await
}

/// Spawns `cmd` (a bridge, or a wrapper that runs one) and connects an MCP client to its
/// stdio.
async fn connect(cmd: Command) -> Bridge {
    connect_caps(cmd, ClientCapabilities::default()).await
}

/// `connect`, the harness declaring `caps`.
async fn connect_caps(mut cmd: Command, caps: ClientCapabilities) -> Bridge {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    let client = ClientConfig::new(caps, Implementation::new("axle-bridge-test", "0"))
        .serve((stdout, stdin))
        .await
        .expect("initialize the bridge over stdio");
    Bridge { child, client }
}

impl Bridge {
    async fn call(&self, name: &'static str) -> (bool, String) {
        let r = self
            .client
            .call_tool(CallToolRequestParams::new(name))
            .await
            .unwrap();
        let text = r
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("");
        (r.is_error == Some(true), text)
    }

    /// `whoami`'s session, sent with `_meta[key] = native` when `native` is given.
    async fn session_with_meta(&self, key: &str, native: Option<&str>) -> String {
        session_with_meta(&self.client, key, native).await
    }

    /// Closes stdin, waits for exit; returns the exit status success and stderr.
    async fn close(mut self) -> (bool, String) {
        self.client.cancel().await.unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("bridge exits after stdin closes")
            .unwrap();
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        (status.success(), stderr)
    }
}

/// `whoami`'s session through `client`, sent with `_meta[key] = native` when `native` is
/// given.
async fn session_with_meta(client: &Client, key: &str, native: Option<&str>) -> String {
    let mut params = CallToolRequestParams::new("whoami");
    if let Some(native) = native {
        let mut meta = rmcp::model::RequestMetaObject::new();
        meta.insert(key.to_string(), Value::from(native));
        params.meta = Some(meta);
    }
    let r = client.call_tool(params).await.unwrap();
    let text: String = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect();
    assert_ne!(r.is_error, Some(true), "{text}");
    let me: Value = serde_json::from_str(&text).unwrap();
    me["session"].as_str().unwrap().to_string()
}

fn session_file(home: &Path) -> PathBuf {
    home.join(".axl")
        .join("sessions")
        .join(format!("{}.json", std::process::id()))
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn bridge_without_token_fails_open() {
    let home = TempDir::new();
    let work = TempDir::new();
    let bridge = spawn_bridge(
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", "http://127.0.0.1:9"),
        ],
    )
    .await;

    let tools = bridge.client.list_all_tools().await.unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    let mut want: Vec<_> = AxleMcp::tool_definitions()
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    names.sort();
    want.sort();
    assert_eq!(names, want);
    assert!(names.iter().any(|n| n == "whoami"));

    let (is_error, text) = bridge.call("whoami").await;
    assert!(is_error);
    assert!(text.starts_with("axle unavailable:"), "{text}");

    // The session file exists even without a server, so hooks still find the session.
    let file = session_file(&home.0);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved["harness"], "test-harness");
    // The home dir is no repository: a local project for that folder.
    let key = saved["project_key"].as_str().unwrap();
    assert!(key.starts_with("local/"), "{key}");
    assert_eq!(saved["server_url"], "http://127.0.0.1:9");
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(&home.0.join(".axl").join("sessions")), 0o700);

    let (ok, _stderr) = bridge.close().await;
    assert!(ok, "exit code 0 on stdin close");
    assert!(!file.exists(), "session file removed on exit");
}

/// Each request's path and `X-Axl-Client-Version`.
type SeenVersions = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// A server that answers every request 426 (this client is below its `min_client`) and
/// records what each request sent.
async fn too_old_server(seen: SeenVersions) -> String {
    use axum::http::{HeaderMap, StatusCode, Uri};
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let seen = seen.clone();
        async move {
            let client = headers
                .get("x-axl-client-version")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            seen.lock().unwrap().push((uri.path().to_string(), client));
            (
                StatusCode::UPGRADE_REQUIRED,
                [
                    ("x-axl-server-version", "99.0.0"),
                    ("x-axl-min-client", "99.0.0"),
                ],
                axum::Json(serde_json::json!({
                    "error": "client_too_old",
                    "min_client": "99.0.0",
                })),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

#[tokio::test]
async fn bridge_below_min_client_tells_the_agent_to_have_the_human_upgrade() {
    let seen = Arc::default();
    let server = too_old_server(Arc::clone(&seen)).await;
    let home = TempDir::new();
    let work = TempDir::new();
    let bridge = spawn_bridge(
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_TOKEN", "axl_test"),
        ],
    )
    .await;
    // Still serves the tool list (fail-open).
    let tools = bridge.client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), AxleMcp::tool_definitions().len());
    let (is_error, text) = bridge.call("whoami").await;
    assert!(is_error, "{text}");
    assert!(text.starts_with("axle unavailable:"), "{text}");
    assert!(
        text.contains("axl upgrade") && text.contains("99.0.0") && text.contains("human"),
        "{text}"
    );
    let (ok, _stderr) = bridge.close().await;
    assert!(ok, "exit code 0");
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty());
    for (path, client) in seen.iter() {
        assert_eq!(
            client.as_deref(),
            Some(axle::version::VERSION),
            "{path} carries X-Axl-Client-Version"
        );
    }
}

store_matrix!(bridge_end_to_end, |store: Arc<dyn Store>| async move {
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), Arc::new(SystemClock), config);
    let warning_store = state.store.clone();
    let token = state.auth.create("bridge").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state)).into_future());

    // Token from ~/.axl/token, project from the nearest .axl file.
    let home = TempDir::new();
    let axl_dir = home.0.join(".axl");
    std::fs::create_dir_all(&axl_dir).unwrap();
    let token_file = axl_dir.join("token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let work = TempDir::new();
    std::fs::write(
        work.0.join(".axl"),
        "project = \"github.com/reyemtech/bridge-e2e\"\n",
    )
    .unwrap();

    let bridge = spawn_bridge_as(
        "codex",
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_HOST", "bridge-budget-e2e"),
        ],
    )
    .await;

    let file = session_file(&home.0);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved["project_key"], "github.com/reyemtech/bridge-e2e");
    assert_eq!(saved["server_url"], server.as_str());
    let session_id = saved["session_id"].as_str().unwrap().to_string();
    assert_eq!(
        uuid::Uuid::parse_str(&session_id)
            .unwrap()
            .get_version_num(),
        7
    );

    // Registered through /v1/register before any MCP call (/mcp would also create it).
    let sid: axle::domain::SessionId = session_id.parse().unwrap();
    let mut registered = false;
    for _ in 0..100 {
        if store.get_session(sid).await.unwrap().is_some() {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(registered, "bridge registers its session at startup");

    let tools = bridge.client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), AxleMcp::tool_definitions().len());

    let (is_error, text) = bridge.call("whoami").await;
    assert!(!is_error, "{text}");
    let me: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(me["project"]["key"], "github.com/reyemtech/bridge-e2e");
    assert_eq!(me["harness"], "codex");
    assert_eq!(me["session"], session_id.as_str());
    let host = me["host"].as_str().unwrap();
    assert!(
        !host.is_empty() && !host.contains('.'),
        "short host: {host}"
    );

    let now = OffsetDateTime::now_utc();
    warning_store
        .record_account_limits(&LimitReport {
            account_name: None,
            key: AccountKey {
                host: "bridge-budget-e2e".into(),
                harness: "codex".into(),
                account_ref: "opaque-bridge-test-ref".into(),
            },
            source: LimitSource::CodexAppServer,
            plan: Some("plus".into()),
            session: sid,
            observed_at: now,
            received_at: now,
            windows: vec![LimitWindow {
                minutes: 300,
                used_percent: 95.0,
                resets_at: Some(now + TimeDuration::hours(2)),
            }],
        })
        .await
        .unwrap();
    let (_, warned) = bridge.call("whoami").await;
    assert!(warned.contains("Usage warning"), "{warned}");
    assert!(warned.contains("5h"), "{warned}");
    assert!(!warned.contains("opaque-bridge-test-ref"), "{warned}");
    let (_, deduped) = bridge.call("whoami").await;
    assert!(!deduped.contains("Usage warning"), "{deduped}");

    // Bad calls are the server's answer, not an outage, and keep the connection: bad
    // arguments, and an unknown tool (a JSON-RPC error from the server).
    for name in ["send_message", "no_such_tool"] {
        let (is_error, text) = bridge.call(name).await;
        assert!(is_error, "{name}: {text}");
        assert!(!text.starts_with("axle unavailable"), "{name}: {text}");
        assert!(!text.is_empty(), "{name}");
    }
    let (is_error, text) = bridge.call("whoami").await;
    assert!(!is_error, "{text}");

    let (ok, stderr) = bridge.close().await;
    assert!(ok, "exit code 0 on stdin close");
    assert!(!file.exists(), "session file removed on exit");
    assert!(!stderr.contains(&token), "token must never be logged");
    assert!(
        stderr.lines().all(|line| {
            !line.starts_with("axle unavailable:")
                || line.contains("wake: none (no Codex thread recorded yet")
        }),
        "{stderr}"
    );
});

/// A real server on a random port, and `home`'s `~/.axl/token` for it: `(server url, token)`.
async fn live_server(store: Arc<dyn Store>, home: &Path) -> (String, String) {
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    let token = state.auth.create("bridge").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state)).into_future());
    let axl_dir = home.join(".axl");
    std::fs::create_dir_all(&axl_dir).unwrap();
    let token_file = axl_dir.join("token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    (server, token)
}

async fn send_urgent_mail(server: &str, token: &str, host: &str, harness: &str) {
    let session = uuid::Uuid::now_v7().to_string();
    let headers = [
        ("x-axl-project", "github.com/reyemtech/bridge-notice-test"),
        ("x-axl-host", "notice-sender"),
        ("x-axl-harness", "test-harness"),
        ("x-axl-session", session.as_str()),
    ]
    .into_iter()
    .map(|(name, value)| {
        (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            reqwest::header::HeaderValue::from_str(value).unwrap(),
        )
    })
    .collect();
    let transport = rmcp::transport::StreamableHttpClientTransport::from_config(
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
            format!("{server}/mcp"),
        )
        .auth_header(token.to_string())
        .custom_headers(headers),
    );
    let client = rmcp::model::ClientConfig::new(
        rmcp::model::ClientCapabilities::default(),
        rmcp::model::Implementation::new("bridge-notice-test", "0"),
    )
    .serve(transport)
    .await
    .unwrap();
    let result = client
        .call_tool(
            CallToolRequestParams::new("send_message").with_arguments(serde_json::json!({
                "to": {"agent": format!("github.com/reyemtech/bridge-notice-test/{host}/{harness}")},
                "subject": "urgent bridge notice",
                "body": "please inspect this",
                "importance": "urgent"
            }).as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));
    client.cancel().await.unwrap();
}

const OPENCODE_META: &str = "ai.opencode/sessionID";

fn process_session(home: &Path) -> String {
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(session_file(home)).unwrap()).unwrap();
    saved["session_id"].as_str().unwrap().to_string()
}

store_matrix!(
    bridge_delivers_urgent_mail_once_and_skips_hook_harnesses,
    |store: Arc<dyn Store>| async move {
        let home = TempDir::new();
        let work = TempDir::new();
        let (server, token) = live_server(store, &home.0).await;
        let project = "github.com/reyemtech/bridge-notice-test";

        let opencode_host = "bridge-notice-opencode";
        let opencode_env = [
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_HOST", opencode_host),
            ("AXL_PROJECT", project),
        ];
        let opencode = spawn_bridge_as("opencode", &work.0, &opencode_env).await;
        assert!(!opencode.call("whoami").await.0);
        send_urgent_mail(&server, &token, opencode_host, "opencode").await;
        let (_, first) = opencode.call("whoami").await;
        assert!(first.contains("Urgent axl message"), "{first}");
        let (_, second) = opencode.call("whoami").await;
        assert!(!second.contains("Urgent axl message"), "{second}");
        opencode.close().await;

        let codex_host = "bridge-notice-codex";
        let codex_env = [
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_HOST", codex_host),
            ("AXL_PROJECT", project),
        ];
        let codex = spawn_bridge_as("codex", &work.0, &codex_env).await;
        assert!(!codex.call("whoami").await.0);
        send_urgent_mail(&server, &token, codex_host, "codex").await;
        let (_, codex_result) = codex.call("whoami").await;
        assert!(
            !codex_result.contains("Urgent axl message"),
            "{codex_result}"
        );
        codex.close().await;
    }
);

// OpenCode's shared service runs one MCP server for every chat and tells them apart only by
// `_meta["ai.opencode/sessionID"]` on each request: each chat is its own Axle session, the
// same chat keeps its session, and a request without the key uses the process session.
store_matrix!(
    opencode_meta_splits_sessions,
    |store: Arc<dyn Store>| async move {
        let home = TempDir::new();
        let (server, _token) = live_server(store.clone(), &home.0).await;
        let work = TempDir::new();
        std::fs::write(
            work.0.join(".axl"),
            "project = \"github.com/reyemtech/oc\"\n",
        )
        .unwrap();
        let bridge = spawn_bridge_as(
            "opencode",
            &work.0,
            &[
                ("HOME", home.0.to_str().unwrap()),
                ("AXL_SERVER_URL", server.as_str()),
            ],
        )
        .await;
        let process = process_session(&home.0);

        let a = bridge
            .session_with_meta(OPENCODE_META, Some("ses_chat_a"))
            .await;
        let b = bridge
            .session_with_meta(OPENCODE_META, Some("ses_chat_b"))
            .await;
        assert_ne!(a, b, "two OpenCode chats are two Axle sessions");
        assert_ne!(a, process);
        assert_ne!(b, process);
        assert_eq!(
            bridge
                .session_with_meta(OPENCODE_META, Some("ses_chat_a"))
                .await,
            a,
            "the same chat keeps its session"
        );
        assert_eq!(
            bridge.session_with_meta(OPENCODE_META, None).await,
            process,
            "no _meta: the process session, as before"
        );
        // Both chats are registered and heartbeat as their own sessions of one agent.
        let sa = store
            .get_session(a.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let sb = store
            .get_session(b.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sa.agent_id, sb.agent_id);
        // On disk the native ids are only hashed, in a 0600 file next to the session file.
        let natives = session_file(&home.0).with_extension("natives.json");
        let text = std::fs::read_to_string(&natives).unwrap();
        assert!(!text.contains("ses_chat_a") && text.contains(&a), "{text}");
        assert_eq!(mode(&natives), 0o600);
        let (ok, stderr) = bridge.close().await;
        assert!(ok, "{stderr}");
        assert!(!stderr.contains("ses_chat_a"), "{stderr}");
        assert!(!stderr.contains("axle unavailable"), "{stderr}");
    }
);

// A chat idle past the window loses its upstream connection, so a long-running OpenCode
// service does not keep one client per chat it ever saw; the chat keeps its session and
// reconnects as it when it calls again.
store_matrix!(idle_chat_evicts_upstream_and_keeps_session, |store: Arc<
    dyn Store,
>| async move {
    let home = TempDir::new();
    let (server, token) = live_server(store, &home.0).await;
    let env = Env::from_pairs([
        ("HOME", home.0.to_str().unwrap()),
        ("AXL_SERVER_URL", server.as_str()),
        ("AXL_TOKEN", token.as_str()),
        ("AXL_HEARTBEAT_MS", "50"),
        // Wide enough that a loaded machine cannot evict before the checks that follow
        // the calls; the eviction itself is polled for, never slept on.
        ("AXL_NATIVE_IDLE_MS", "3000"),
        ("AXL_PROJECT", "github.com/reyemtech/oc-idle"),
    ]);
    let cfg = axle::bridge::Config::resolve("opencode", &home.0, &env);
    let bridge = axle::bridge::Bridge::new(cfg);
    let presence = tokio::spawn(bridge.clone().presence_loop());
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    let server_side = bridge.clone();
    tokio::spawn(async move {
        if let Ok(running) = server_side.serve(tokio::io::split(theirs)).await {
            let _ = running.waiting().await;
        }
    });
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("axle-bridge-test", "0"),
    )
    .serve(tokio::io::split(ours))
    .await
    .unwrap();

    let a = session_with_meta(&client, OPENCODE_META, Some("ses_idle")).await;
    let sid: axle::domain::SessionId = a.parse().unwrap();
    assert!(bridge.upstream_sessions().await.contains(&sid));
    let mut evicted = false;
    for _ in 0..600 {
        if !bridge.upstream_sessions().await.contains(&sid) {
            evicted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(evicted, "an idle chat's upstream connection is closed");
    assert_eq!(
        session_with_meta(&client, OPENCODE_META, Some("ses_idle")).await,
        a,
        "the chat comes back as the same session"
    );
    assert!(
        bridge.upstream_sessions().await.contains(&sid),
        "and reconnects"
    );
    presence.abort();
    let _ = client.cancel().await;
});

// Chat sessions belong to the token that registered them. After the token changes (while
// the bridge runs, or across a restart) a chat gets a new working session instead of the
// old token's; a mapped session the server refuses as another token's is dropped and the
// chat registers again once.
store_matrix!(
    opencode_token_change_gives_chats_new_sessions,
    |store: Arc<dyn Store>| async move {
        let state = test_state(store);
        let one = state.auth.create("one").await.unwrap().1;
        let two = state.auth.create("two").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state, listener);
        let home = TempDir::new();
        let axl_dir = home.0.join(".axl");
        std::fs::create_dir_all(&axl_dir).unwrap();
        let token_file = axl_dir.join("token");
        let use_token = |t: &str| {
            std::fs::write(&token_file, format!("{t}\n")).unwrap();
            std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        use_token(&one);
        let work = TempDir::new();
        let project = "github.com/reyemtech/oc-token";
        std::fs::write(work.0.join(".axl"), format!("project = \"{project}\"\n")).unwrap();
        let env = [
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
        ];

        let bridge = spawn_bridge_as("opencode", &work.0, &env).await;
        let a = bridge.session_with_meta(OPENCODE_META, Some("ses_t")).await;
        // The token changes under the running bridge: the chat gets a new, working session.
        use_token(&two);
        let b = bridge.session_with_meta(OPENCODE_META, Some("ses_t")).await;
        assert_ne!(a, b, "a session of the old token is not reused");
        let (ok, stderr) = bridge.close().await;
        assert!(ok, "{stderr}");
        assert!(
            !stderr.contains(&two) && !stderr.contains(&one),
            "no token in logs"
        );
        let natives = session_file(&home.0).with_extension("natives.json");
        let text = std::fs::read_to_string(&natives).unwrap();
        assert!(
            !text.contains(&two) && !text.contains(&one),
            "no token on disk: {text}"
        );

        // After a restart with the same token, the chat resumes that session.
        let bridge = spawn_bridge_as("opencode", &work.0, &env).await;
        assert_eq!(
            bridge.session_with_meta(OPENCODE_META, Some("ses_t")).await,
            b
        );
        bridge.close().await;

        // A map entry for the current context whose session the server holds for another
        // token (as after a switch the map cannot see): refused, dropped, registered again.
        let foreign = axle::domain::SessionId::new();
        let res = reqwest::Client::new()
            .post(format!("{server}/v1/register"))
            .bearer_auth(&one)
            .json(&serde_json::json!({
                "session_id": foreign, "host": "elsewhere", "harness": "opencode",
                "project_key": project,
            }))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success(), "{}", res.status());
        let map = serde_json::json!({
            "context": axle::bridge::natives::context(&server, None, Some(project), &two),
            "sessions": { axle::bridge::natives::hash_native("ses_m"): foreign },
        });
        std::fs::write(&natives, map.to_string()).unwrap();
        let bridge = spawn_bridge_as("opencode", &work.0, &env).await;
        let m = bridge.session_with_meta(OPENCODE_META, Some("ses_m")).await;
        assert_ne!(m, foreign.to_string());
        assert_eq!(
            bridge.session_with_meta(OPENCODE_META, Some("ses_m")).await,
            m,
            "and keeps the new one"
        );
        let (ok, stderr) = bridge.close().await;
        assert!(ok, "{stderr}");
    }
);

// The chat map also belongs to the scope (`X-Axl-Scope`): after `axl scope use` (here,
// `scope` in config.toml) a restarted bridge gives each chat a new session, and keeps it.
store_matrix!(
    opencode_scope_switch_gives_chats_new_sessions,
    |store: Arc<dyn Store>| async move {
        let home = TempDir::new();
        let (server, _token) = live_server(store, &home.0).await;
        let work = TempDir::new();
        std::fs::write(
            work.0.join(".axl"),
            "project = \"github.com/reyemtech/oc-scope\"\n",
        )
        .unwrap();
        let env = [
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
        ];
        let bridge = spawn_bridge_as("opencode", &work.0, &env).await;
        let unscoped = bridge.session_with_meta(OPENCODE_META, Some("ses_s")).await;
        bridge.close().await;

        std::fs::write(
            home.0.join(".axl").join("config.toml"),
            format!("server_url = \"{server}\"\nscope = \"default\"\n"),
        )
        .unwrap();
        let bridge = spawn_bridge_as("opencode", &work.0, &env).await;
        let scoped = bridge.session_with_meta(OPENCODE_META, Some("ses_s")).await;
        assert_ne!(
            scoped, unscoped,
            "another scope: a new session for the chat"
        );
        assert_eq!(
            bridge.session_with_meta(OPENCODE_META, Some("ses_s")).await,
            scoped
        );
        let (ok, stderr) = bridge.close().await;
        assert!(ok, "{stderr}");
    }
);

store_matrix!(non_opencode_harness_ignores_meta, |store: Arc<
    dyn Store,
>| async move {
    let home = TempDir::new();
    let (server, _token) = live_server(store, &home.0).await;
    let work = TempDir::new();
    let bridge = spawn_bridge(
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
        ],
    )
    .await;
    let process = process_session(&home.0);
    for native in [Some("ses_x"), Some("ses_y"), None] {
        assert_eq!(
            bridge.session_with_meta(OPENCODE_META, native).await,
            process,
            "{native:?}"
        );
    }
    let (ok, stderr) = bridge.close().await;
    assert!(ok, "{stderr}");
});

/// What a fake server saw on `/v1`: (endpoint, authorization header, body).
type Seen = Arc<Mutex<Vec<(&'static str, String, Value)>>>;

/// A fake `/v1` that records requests and answers register with 200. The first heartbeat
/// gets 404 (a server that forgot the session), the second a 500 whose body is `x` then
/// two-byte characters (so byte 200 is mid-character), later ones 200.
async fn fake_v1(seen: Seen) -> String {
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;

    fn record(seen: &Seen, what: &'static str, headers: &HeaderMap, body: Value) -> usize {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut seen = seen.lock().unwrap();
        seen.push((what, auth, body));
        seen.iter().filter(|(w, _, _)| *w == what).count()
    }
    let reg = seen.clone();
    let beat = seen.clone();
    let lim = seen.clone();
    let app = axum::Router::new()
        .route(
            "/v1/limits",
            post(
                move |headers: HeaderMap, body: axum::Json<Value>| async move {
                    record(&lim, "limits", &headers, body.0);
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/v1/register",
            post(
                move |headers: HeaderMap, body: axum::Json<Value>| async move {
                    record(&reg, "register", &headers, body.0);
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/v1/heartbeat",
            post(
                move |headers: HeaderMap, body: axum::Json<Value>| async move {
                    match record(&beat, "heartbeat", &headers, body.0) {
                        1 => (StatusCode::NOT_FOUND, String::new()),
                        2 => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("x{}", "é".repeat(150)),
                        ),
                        _ => (StatusCode::OK, String::new()),
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

#[tokio::test]
async fn bridge_heartbeats_and_reregisters_when_forgotten() {
    let seen: Seen = Arc::default();
    let server = fake_v1(seen.clone()).await;
    let home = TempDir::new();
    let work = TempDir::new();
    let bridge = spawn_bridge(
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_TOKEN", "tok-123"),
            ("AXL_PROJECT", "github.com/reyemtech/beat"),
            ("AXL_HEARTBEAT_MS", "50"),
        ],
    )
    .await;

    // Expect: register, heartbeat (404), register again, heartbeat (500), and heartbeats
    // that keep coming after the 500.
    let mut log = vec![];
    for _ in 0..200 {
        log = seen.lock().unwrap().clone();
        if log.iter().filter(|(w, _, _)| *w == "heartbeat").count() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let order: Vec<_> = log.iter().map(|(w, _, _)| *w).take(5).collect();
    assert_eq!(
        order,
        [
            "register",
            "heartbeat",
            "register",
            "heartbeat",
            "heartbeat"
        ]
    );
    assert!(log.iter().filter(|(w, _, _)| *w == "heartbeat").count() >= 4);

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(session_file(&home.0)).unwrap()).unwrap();
    for (what, auth, body) in &log {
        assert_eq!(auth, "Bearer tok-123", "{what}");
        assert_eq!(body["session_id"], saved["session_id"], "{what}");
        if *what == "register" {
            assert_eq!(body["harness"], "test-harness");
            assert_eq!(body["project_key"], "github.com/reyemtech/beat");
            assert!(body["host"].as_str().is_some_and(|h| !h.is_empty()));
            // The harness process (this test, the bridge's parent), for session handoff.
            assert_eq!(body["harness_pid"], std::process::id(), "{what}");
        }
    }

    let (ok, stderr) = bridge.close().await;
    assert!(ok, "exit code 0 on stdin close");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(stderr.contains("heartbeat rejected (500"), "{stderr}");
    assert!(!stderr.contains("tok-123"), "token must never be logged");
}

#[tokio::test]
async fn bridge_heartbeat_carries_the_hooks_turn_state() {
    let seen: Seen = Arc::default();
    let server = fake_v1(seen.clone()).await;
    let home = TempDir::new();
    let work = TempDir::new();
    let bridge = spawn_bridge(
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_TOKEN", "tok-123"),
            ("AXL_HEARTBEAT_MS", "50"),
        ],
    )
    .await;
    let beats = |seen: &Seen| -> Vec<Value> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(w, _, _)| *w == "heartbeat")
            .map(|(_, _, b)| b.clone())
            .collect()
    };
    for _ in 0..200 {
        if !beats(&seen).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // No turn file yet: the old shape.
    assert!(
        beats(&seen)[0].get("turn_state").is_none(),
        "{:?}",
        beats(&seen)
    );

    // A hook records idle; a later heartbeat carries it, with the time it was written.
    let turn = axle::bridge::session_file::turn_path(&home.0, std::process::id());
    let at = time::macros::datetime!(2026-11-28 9:00:01.5 UTC);
    axle::bridge::session_file::write_turn(&turn, axle::domain::TurnState::Idle, at).unwrap();
    let mut carried = false;
    for _ in 0..200 {
        if beats(&seen)
            .iter()
            .any(|b| b["turn_state"] == "idle" && b["turn_state_at"] == "2026-11-28T09:00:01.5Z")
        {
            carried = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(carried, "{:?}", beats(&seen));

    let (ok, _) = bridge.close().await;
    assert!(ok);
    assert!(!turn.exists(), "the turn file goes with the session file");
}

#[tokio::test]
async fn bridge_posts_limits_file_once_with_account_name() {
    let seen: Seen = Arc::default();
    let server = fake_v1(seen.clone()).await;
    let home = TempDir::new();
    let work = TempDir::new();
    // What `axl statusline` leaves for this harness (the test process is the bridge's
    // parent, so its pid names the file).
    let file = axle::statusline::limits_path(&home.0, std::process::id());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        r#"{"account_ref":"default","account_name":"work","source":"claude_statusline","plan":null,"observed_at":"2026-12-01T12:00:00Z","windows":[{"minutes":300,"used_percent":62.5,"resets_at":null}]}"#,
    )
    .unwrap();
    let bridge = spawn_bridge(
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_TOKEN", "tok-123"),
            ("AXL_HEARTBEAT_MS", "50"),
        ],
    )
    .await;
    let of = |what: &str| -> Vec<Value> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(w, _, _)| *w == what)
            .map(|(_, _, b)| b.clone())
            .collect()
    };
    for _ in 0..200 {
        if !of("limits").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let posted = of("limits");
    assert_eq!(posted.len(), 1, "{posted:?}");
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(session_file(&home.0)).unwrap()).unwrap();
    assert_eq!(posted[0]["session_id"], saved["session_id"]);
    assert_eq!(posted[0]["harness"], "test-harness");
    assert_eq!(posted[0]["source"], "claude_statusline");
    assert_eq!(posted[0]["account_name"], "work");
    assert_eq!(posted[0]["windows"][0]["used_percent"], 62.5);
    // More heartbeats, the file unchanged: not sent again.
    let beats = of("heartbeat").len();
    for _ in 0..200 {
        if of("heartbeat").len() >= beats + 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(of("heartbeat").len() >= beats + 4);
    assert_eq!(of("limits").len(), 1);
    let (ok, stderr) = bridge.close().await;
    assert!(ok, "{stderr}");
    assert!(!file.exists(), "the limits file goes with the session file");
}

// ---------------------------------------------------------------- wake listener

use axle::bridge::wake::{PokeOutcome, WakeAdapter, wake_loop};
use axle::domain::{TurnState, WakeChannel, WakeOutcome, WakeTrigger};
use axle::events::Event;

/// Records every poke (and whether it might steer) and answers with `outcome`.
struct Recording {
    pokes: Mutex<Vec<String>>,
    steers: Mutex<Vec<bool>>,
    outcome: PokeOutcome,
}

#[async_trait::async_trait]
impl WakeAdapter for Recording {
    fn channel(&self) -> WakeChannel {
        WakeChannel::ClaudeSocket
    }
    async fn check(&self) -> bool {
        true
    }
    async fn turn_state(&self) -> Option<TurnState> {
        None
    }
    async fn poke(&self, text: &str) -> PokeOutcome {
        self.pokes.lock().unwrap().push(text.to_string());
        self.outcome.clone()
    }
    async fn deliver(&self, d: &axle::bridge::wake::Delivery) -> PokeOutcome {
        self.steers.lock().unwrap().push(d.steer_ok);
        self.poke(&d.text).await
    }
}

fn wake_config(server: &str, token: &str) -> axle::bridge::Config {
    let env = Env::from_pairs([
        ("AXL_SERVER_URL", server),
        ("AXL_TOKEN", token),
        ("AXL_HEARTBEAT_MS", "50"),
        ("AXL_PROJECT", "github.com/reyemtech/wake"),
    ]);
    axle::bridge::Config::resolve("test-harness", Path::new("/"), &env)
}

async fn register(server: &str, token: &str, cfg: &axle::bridge::Config) {
    let res = reqwest::Client::new()
        .post(format!("{server}/v1/register"))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "session_id": cfg.session_id, "host": cfg.host, "harness": cfg.harness,
            "project_key": cfg.project_key,
        }))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{}", res.status());
}

fn serve(state: AppState, listener: tokio::net::TcpListener) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).into_future().await;
    })
}

fn test_state(store: Arc<dyn Store>) -> AppState {
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    AppState::new(store, Arc::new(SystemClock), config)
}

async fn wait_for<F: Fn() -> bool>(what: &str, f: F) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

store_matrix!(
    bridge_forwards_wake_to_adapter_and_reports_result,
    |store: Arc<dyn Store>| async move {
        let state = test_state(store);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);

        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;
        let adapter = Arc::new(Recording {
            steers: Mutex::new(Vec::new()),
            pokes: Mutex::default(),
            outcome: PokeOutcome::Sent,
        });
        let bridge = axle::bridge::Bridge::new(cfg);
        let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));

        // The results the server publishes (the UI's view of an attempt).
        let mut results = state.bus.subscribe();
        // Let the bridge's stream subscribe, then wake it (and some other session).
        tokio::time::sleep(Duration::from_millis(500)).await;
        let wake = |s, text: &str| Event::WakeRequested {
            session: s,
            task: None,
            trigger: WakeTrigger::HumanPost,
            text: text.into(),
            steer_ok: true,
            id: None,
            model: None,
        };
        state
            .bus
            .publish(wake(axle::domain::SessionId::new(), "not for us"))
            .await
            .unwrap();
        state
            .bus
            .publish(wake(session, "[axl from human] hello"))
            .await
            .unwrap();

        wait_for("the poke", || !adapter.pokes.lock().unwrap().is_empty()).await;
        assert_eq!(
            *adapter.pokes.lock().unwrap(),
            ["[axl from human] hello".to_string()]
        );
        // The server's steer permission reaches the adapter.
        assert_eq!(*adapter.steers.lock().unwrap(), [true]);
        let got = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Event::WakeResult {
                    session: s,
                    outcome,
                    ..
                } = results.recv().await.unwrap()
                {
                    return (s, outcome);
                }
            }
        })
        .await
        .expect("the bridge reports the outcome");
        assert_eq!(got, (session, WakeOutcome::Sent));
        looped.abort();
    }
);

// A bridge that switched binaries in place (`reexec`) loses nothing published while its
// listener was stopped: its first stream asks the server for a replay, and what the old
// process already took is not delivered twice.
store_matrix!(
    resumed_bridge_replays_wakes_published_in_the_gap,
    |store: Arc<dyn Store>| async move {
        let state = test_state(store);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);

        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;
        let wake = |s, text: &str, id: &str| Event::WakeRequested {
            session: s,
            task: None,
            trigger: WakeTrigger::HumanPost,
            text: text.into(),
            steer_ok: false,
            id: Some(id.into()),
            model: None,
        };
        let stopped = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        // Taken by the old process just before it stopped; then, with no listener at all,
        // one wake for this session and one for another.
        for event in [
            wake(session, "already taken", "wake-old"),
            wake(session, "in the gap", "wake-gap"),
            wake(axle::domain::SessionId::new(), "not for us", "wake-other"),
        ] {
            state.bus.publish(event).await.unwrap();
        }
        let adapter = Arc::new(Recording {
            steers: Mutex::new(Vec::new()),
            pokes: Mutex::default(),
            outcome: PokeOutcome::Sent,
        });
        let bridge = axle::bridge::Bridge::new(cfg);
        bridge.resume_listeners(Some(stopped - 500), &["wake-old".to_string()]);
        let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));

        wait_for("the gap's wake", || {
            !adapter.pokes.lock().unwrap().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        state
            .bus
            .publish(wake(session, "live", "wake-live"))
            .await
            .unwrap();
        wait_for("the live wake", || adapter.pokes.lock().unwrap().len() >= 2).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            *adapter.pokes.lock().unwrap(),
            ["in the gap".to_string(), "live".to_string()],
            "the gap's wake once, nothing taken before, nothing twice"
        );
        looped.abort();
    }
);

// ---------------------------------------------------------------- durable reconcile

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn recording() -> Arc<Recording> {
    Arc::new(Recording {
        steers: Mutex::default(),
        pokes: Mutex::default(),
        outcome: PokeOutcome::Sent,
    })
}

async fn human_mail(state: &AppState, to: axle::domain::Address, body: &str) {
    state
        .messages
        .send(
            &axle::domain::Actor::Human,
            axle::service::messages::NewMessage {
                to,
                subject: None,
                body: body.into(),
                importance: axle::domain::Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
}

/// A resumed bridge whose stream position (from the old process's wake book) and stop
/// time are `at`, so its replay starts there.
fn resumed_at(cfg: axle::bridge::Config, at: u64) -> axle::bridge::Bridge {
    let session = cfg.session_id;
    let bridge = axle::bridge::Bridge::new(cfg);
    bridge.resume_listeners(Some(at), &[]);
    bridge.restore_wake_books(vec![(
        session,
        axle::bridge::reexec::WakeBook {
            cursor: Some(at),
            ..Default::default()
        },
    )]);
    bridge
}

// Events are hints: mail whose wake the replay after a switch does not carry (its outbox
// row stamped before the old process's last position, committed after it) is still
// announced, once, by the durable reconcile the first `Cursor` starts.
store_matrix!(a_switch_reconciles_mail_the_replay_missed, |store: Arc<
    dyn Store,
>| async move {
    let state = test_state(store);
    let token = state.auth.create("wake").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let _srv = serve(state.clone(), listener);

    let cfg = wake_config(&server, &token);
    register(&server, &token, &cfg).await;
    let session = cfg.session_id;
    human_mail(
        &state,
        axle::domain::Address::Session(session),
        "while switching",
    )
    .await;
    // The old process's position is past the message's wake, so no replay carries it.
    let bridge = resumed_at(cfg, unix_ms_now() + 5_000);
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge.clone(), adapter.clone(), session));

    wait_for("the reconcile's wake", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    // Later streams (none here) and later positions do not repeat it.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 1, "{pokes:?}");
    assert!(
        pokes[0].contains("1 unread Axle message is waiting"),
        "{pokes:?}"
    );
    assert_eq!(*adapter.steers.lock().unwrap(), [false], "never steers");
    looped.abort();
});

// A replay that already handed over a mail wake makes the reconcile moot: the session
// reads its whole inbox for that wake, so no second one is queued.
store_matrix!(
    a_replayed_mail_wake_is_not_doubled_by_the_reconcile,
    |store: Arc<dyn Store>| async move {
        let state = test_state(store);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);

        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;
        let before = unix_ms_now() - 1_000;
        human_mail(
            &state,
            axle::domain::Address::Session(session),
            "in the gap",
        )
        .await;
        state
            .bus
            .publish(Event::WakeRequested {
                session,
                task: None,
                trigger: WakeTrigger::DirectMessage,
                text: "mail wake".into(),
                steer_ok: false,
                // A server-made id, whose UUIDv7 time (after the mail) the reconcile asks from.
                id: Some(format!("wake-{}", uuid::Uuid::now_v7())),
                model: None,
            })
            .await
            .unwrap();
        let bridge = resumed_at(cfg, before);
        let adapter = recording();
        let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));

        wait_for("the replayed wake", || {
            adapter
                .pokes
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == "mail wake")
        })
        .await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let pokes = adapter.pokes.lock().unwrap().clone();
        assert!(
            !pokes.iter().any(|p| p.contains("unread Axle message")),
            "no reconcile wake on top: {pokes:?}"
        );
        looped.abort();
    }
);

/// A fake server whose every `/v1/events` stream sends one `Cursor` (always the same
/// position) and ends (or, with `hold`, stays open), and whose `/v1/wake/pending` gives
/// `answers` in turn, the last one again and again. Counts the streams and the reconcile
/// requests.
async fn fake_reconcile_server(
    answers: Vec<(u16, &'static str)>,
    hold: bool,
    streams: Arc<std::sync::atomic::AtomicUsize>,
    asked: Arc<std::sync::atomic::AtomicUsize>,
) -> String {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use std::sync::atomic::Ordering;

    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || async move {
                streams.fetch_add(1, Ordering::SeqCst);
                let first = futures_util::stream::once(async {
                    Ok::<_, std::convert::Infallible>(
                        "event: Cursor\ndata: {\"at\": 1700000000000}\n\n",
                    )
                });
                let rest = futures_util::stream::unfold(hold, |hold| async move {
                    if !hold {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Some((Ok(": keep-alive\n\n"), hold))
                });
                (
                    [("content-type", "text/event-stream")],
                    axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest)),
                )
            }),
        )
        .route(
            "/v1/wake/pending",
            post(move || async move {
                let n = asked.fetch_add(1, Ordering::SeqCst);
                let (status, body) = answers[n.min(answers.len() - 1)];
                (
                    StatusCode::from_u16(status).unwrap(),
                    [("content-type", "application/json")],
                    body,
                )
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

// `poll_now` (a resume from sleep, the safety poll) ends a healthy-looking stream: the
// next one opens at once, not after the heartbeat, and reconciles mail from the last
// position, which wakes the session once.
#[tokio::test]
async fn poll_now_reopens_the_stream_and_reconciles_without_waiting() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let server = fake_reconcile_server(
        vec![(
            200,
            r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#,
        )],
        true,
        streams.clone(),
        asked.clone(),
    )
    .await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_secs(60);
    let session = cfg.session_id;
    let adapter = recording();
    let bridge = axle::bridge::Bridge::new(cfg);
    let looped = tokio::spawn(wake_loop(bridge.clone(), adapter.clone(), session));
    wait_for("the first stream", || streams.load(Ordering::SeqCst) == 1).await;
    // Its first position is taken before the poll.
    tokio::time::sleep(Duration::from_millis(200)).await;
    bridge.poll_now();
    wait_for("a second stream", || streams.load(Ordering::SeqCst) == 2).await;
    wait_for("the reconcile's wake", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    looped.abort();
    assert!(asked.load(Ordering::SeqCst) >= 1);
    assert_eq!(streams.load(Ordering::SeqCst), 2);
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 1, "{pokes:?}");
}

// The safety poll reopens a stream that only looks healthy, every `safety_poll`; zero turns
// it off. A wall clock far ahead of the monotonic one is a resume from sleep.
#[tokio::test]
async fn the_safety_poll_reopens_a_quiet_stream() {
    use axle::bridge::wake::{poll_loop, suspended};
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (poll, want) in [(50, 3), (0, 1)] {
        let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let server = fake_reconcile_server(
            vec![(
                200,
                r#"{"wake": false, "count": 0, "newer": 0, "held": 0, "cursor": null}"#,
            )],
            true,
            streams.clone(),
            asked.clone(),
        )
        .await;
        let mut cfg = wake_config(&server, "tok-1");
        cfg.heartbeat = Duration::from_secs(60);
        cfg.safety_poll = Duration::from_millis(poll);
        let session = cfg.session_id;
        let bridge = axle::bridge::Bridge::new(cfg);
        let looped = tokio::spawn(wake_loop(bridge.clone(), recording(), session));
        let polls = tokio::spawn(poll_loop(bridge));
        if want > 1 {
            wait_for("safety polls", || streams.load(Ordering::SeqCst) >= want).await;
        } else {
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(streams.load(Ordering::SeqCst), 1, "no safety poll when off");
        }
        looped.abort();
        polls.abort();
    }
    assert!(suspended(
        Duration::from_secs(8 * 60 * 60),
        Duration::from_secs(5)
    ));
    assert!(!suspended(Duration::from_secs(5), Duration::from_secs(5)));
}

// An older server without `/v1/wake/pending` (404): no wake, no warning, and it is not
// asked again, however often the stream reconnects.
#[tokio::test]
async fn an_older_server_without_the_reconcile_route_is_left_alone() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let server =
        fake_reconcile_server(vec![(404, "")], false, streams.clone(), asked.clone()).await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let bridge = resumed_at(cfg, unix_ms_now());
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge.clone(), adapter.clone(), session));
    wait_for("several streams", || streams.load(Ordering::SeqCst) >= 5).await;
    looped.abort();
    assert_eq!(asked.load(Ordering::SeqCst), 1, "asked once, then never");
    assert!(adapter.pokes.lock().unwrap().is_empty());
    assert!(bridge.warnings().is_empty(), "{:?}", bridge.warnings());
}

// A stream that ends after reaching a position is followed by a reconcile from it on the
// next stream, even without a switch; the same position never queues a second wake.
#[tokio::test]
async fn a_reconnect_reconciles_once_per_position() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let server = fake_reconcile_server(
        vec![(
            200,
            r#"{"wake": true, "count": 2, "newer": 2, "held": 0, "cursor": null}"#,
        )],
        false,
        streams.clone(),
        asked.clone(),
    )
    .await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let adapter = recording();
    let bridge = axle::bridge::Bridge::new(cfg);
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the reconnect's wake", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    wait_for("more streams", || streams.load(Ordering::SeqCst) >= 6).await;
    looped.abort();
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 1, "{pokes:?}");
    assert!(pokes[0].contains("2 unread Axle messages are"), "{pokes:?}");
    assert!(asked.load(Ordering::SeqCst) >= 1);
}

// Held mail (wake-ups paused, quiet hours, peer mail while busy) and a failed request are
// asked about again on an open stream, until the answer is a wake: delivered once.
#[tokio::test]
async fn a_held_or_failed_reconcile_is_asked_again_until_it_wakes() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let server = fake_reconcile_server(
        vec![
            (
                200,
                r#"{"wake": false, "count": 0, "newer": 1, "held": 1, "cursor": null}"#,
            ),
            (503, "busy"),
            (
                200,
                r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#,
            ),
        ],
        true,
        streams.clone(),
        asked.clone(),
    )
    .await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let bridge = resumed_at(cfg, unix_ms_now());
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the wake once the hold ends", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    looped.abort();
    assert_eq!(
        asked.load(Ordering::SeqCst),
        3,
        "asked until it woke, then not"
    );
    assert_eq!(streams.load(Ordering::SeqCst), 1, "on one open stream");
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 1, "{pokes:?}");
    assert!(pokes[0].contains("1 unread Axle message is"), "{pokes:?}");
}

// Waking mail beside held mail: the notice for the waking mail does not settle the
// reconcile, which keeps asking (without repeating the same notice) until the held mail
// wakes too.
#[tokio::test]
async fn held_mail_beside_waking_mail_is_asked_about_after_the_notice() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let both = r#"{"wake": true, "count": 1, "newer": 2, "held": 1, "cursor": null}"#;
    let server = fake_reconcile_server(
        vec![
            (200, both),
            (200, both),
            (200, both),
            (
                200,
                r#"{"wake": true, "count": 2, "newer": 2, "held": 0, "cursor": null}"#,
            ),
        ],
        true,
        streams.clone(),
        asked.clone(),
    )
    .await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let bridge = resumed_at(cfg, unix_ms_now());
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the notice once the hold ends", || {
        adapter.pokes.lock().unwrap().len() >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    looped.abort();
    assert_eq!(
        asked.load(Ordering::SeqCst),
        4,
        "asked until all of it woke"
    );
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(
        pokes.len(),
        2,
        "one notice per answer that changed: {pokes:?}"
    );
    assert!(pokes[0].contains("1 unread Axle message is"), "{pokes:?}");
    assert!(pokes[1].contains("2 unread Axle messages are"), "{pokes:?}");
}

// An unknown session's 404 names its error: unlike an older server's bare 404 it does not
// stop the reconcile for good, so the next stream asks again.
#[tokio::test]
async fn an_unknown_sessions_404_does_not_turn_the_reconcile_off() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let server = fake_reconcile_server(
        vec![
            (404, r#"{"error": "unknown session"}"#),
            (
                200,
                r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#,
            ),
        ],
        false,
        streams.clone(),
        asked.clone(),
    )
    .await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let bridge = resumed_at(cfg, unix_ms_now());
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the next stream's wake", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    looped.abort();
    assert!(asked.load(Ordering::SeqCst) >= 2);
}

// A replayed mail wake that fails to reach the harness covers nothing either: once it has
// failed, the reconcile asks and announces the mail.
store_matrix!(
    a_failed_replayed_mail_wake_does_not_skip_the_reconcile,
    |store: Arc<dyn Store>| async move {
        let state = test_state(store);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);

        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;
        let before = unix_ms_now() - 1_000;
        human_mail(
            &state,
            axle::domain::Address::Session(session),
            "in the gap",
        )
        .await;
        state
            .bus
            .publish(Event::WakeRequested {
                session,
                task: None,
                trigger: WakeTrigger::DirectMessage,
                text: "mail wake".into(),
                steer_ok: false,
                id: Some("wake-mail".into()),
                model: None,
            })
            .await
            .unwrap();
        let bridge = resumed_at(cfg, before);
        let adapter = Arc::new(Recording {
            steers: Mutex::default(),
            pokes: Mutex::default(),
            outcome: PokeOutcome::Failed("no harness".into()),
        });
        let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
        wait_for("the reconcile's wake after the failure", || {
            let pokes = adapter.pokes.lock().unwrap();
            pokes.first().is_some_and(|p| p == "mail wake")
                && pokes.iter().any(|p| p.contains("unread Axle message"))
        })
        .await;
        looped.abort();
    }
);

/// Fails its first `fails` deliveries, then sends; records every text it was given.
struct Flaky {
    fails: std::sync::atomic::AtomicUsize,
    pokes: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl WakeAdapter for Flaky {
    fn channel(&self) -> WakeChannel {
        WakeChannel::ClaudeSocket
    }
    async fn check(&self) -> bool {
        true
    }
    async fn turn_state(&self) -> Option<TurnState> {
        None
    }
    async fn poke(&self, text: &str) -> PokeOutcome {
        self.pokes.lock().unwrap().push(text.to_string());
        let left = self.fails.load(std::sync::atomic::Ordering::SeqCst);
        if left > 0 {
            self.fails
                .store(left - 1, std::sync::atomic::Ordering::SeqCst);
            PokeOutcome::Failed("not yet".into())
        } else {
            PokeOutcome::Sent
        }
    }
}

// A reconcile notice that does not reach the harness is not the end of it: the server is
// asked again and a new notice goes out, until one is sent.
#[tokio::test]
async fn a_reconcile_notice_that_fails_is_sent_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let server = fake_reconcile_server(
        vec![(
            200,
            r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#,
        )],
        true,
        streams.clone(),
        asked.clone(),
    )
    .await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let bridge = resumed_at(cfg, unix_ms_now());
    let adapter = Arc::new(Flaky {
        fails: AtomicUsize::new(2),
        pokes: Mutex::default(),
    });
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the third notice", || {
        adapter.pokes.lock().unwrap().len() >= 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    looped.abort();
    assert_eq!(
        adapter.pokes.lock().unwrap().len(),
        3,
        "none after the one sent"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 3);
}

// A stream that ends before its first `Cursor` still leaves a reconcile for the next one,
// from when it opened.
#[tokio::test]
async fn a_stream_that_ends_before_its_first_cursor_still_reconciles() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let streams = Arc::new(AtomicUsize::new(0));
    let counted = streams.clone();
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let counted = counted.clone();
                async move {
                    // The first stream ends at once; the next ones reach a position.
                    let body = if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                        ": hello\n\n"
                    } else {
                        "event: Cursor\ndata: {\"at\": 1700000000000}\n\n"
                    };
                    ([("content-type", "text/event-stream")], body)
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(|| async {
                (
                    [("content-type", "application/json")],
                    r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#,
                )
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    wait_for("the reconnect's wake", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    looped.abort();
}

/// Holds every delivery until `release` is set (a harness busy in a long turn), then sends;
/// counts the deliveries started.
struct BusyHarness {
    release: std::sync::atomic::AtomicBool,
    pokes: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl WakeAdapter for BusyHarness {
    fn channel(&self) -> WakeChannel {
        WakeChannel::ClaudeSocket
    }
    async fn check(&self) -> bool {
        true
    }
    async fn turn_state(&self) -> Option<TurnState> {
        None
    }
    async fn poke(&self, text: &str) -> PokeOutcome {
        self.pokes.lock().unwrap().push(text.to_string());
        while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        PokeOutcome::Sent
    }
}

// Reconnects while a reconcile notice waits for a busy harness replace the reconcile, not
// the notice: each later one adopts the notice still waiting, so the session gets one.
#[tokio::test]
async fn reconnects_while_the_harness_is_busy_give_one_notice() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let streams = Arc::new(AtomicUsize::new(0));
    let counted = streams.clone();
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let counted = counted.clone();
                async move {
                    // Each stream reaches a newer position; the first three then end, the
                    // fourth stays open.
                    let n = counted.fetch_add(1, Ordering::SeqCst) as u64;
                    let cursor = format!(
                        "event: Cursor\ndata: {{\"at\": {}}}\n\n",
                        1_700_000_000_000 + n * 1000
                    );
                    let first = futures_util::stream::once(async move {
                        Ok::<_, std::convert::Infallible>(cursor)
                    });
                    let rest = futures_util::stream::unfold(n >= 3, |hold| async move {
                        if !hold {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Some((Ok(": keep-alive\n\n".to_string()), hold))
                    });
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest)),
                    )
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(|| async {
                (
                    [("content-type", "application/json")],
                    r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#,
                )
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let adapter = Arc::new(BusyHarness {
        release: AtomicBool::new(false),
        pokes: Mutex::default(),
    });
    let bridge = resumed_at(cfg, unix_ms_now());
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the open stream", || streams.load(Ordering::SeqCst) >= 4).await;
    // Let the last stream's reconcile ask and settle on the waiting notice.
    tokio::time::sleep(Duration::from_millis(500)).await;
    adapter.release.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(800)).await;
    looped.abort();
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 1, "one notice for the same mail: {pokes:?}");
}

// Reconnects at the same position that each replace a reconcile whose notice failed: an
// attempted notice is not a delivered one, so a later reconcile does not settle on it but
// sends the mail's notice until one reaches the harness.
#[tokio::test]
async fn failed_notices_replaced_by_reconnects_do_not_settle_the_reconcile() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let adapter = Arc::new(Flaky {
        fails: AtomicUsize::new(2),
        pokes: Mutex::default(),
    });
    let streams = Arc::new(AtomicUsize::new(0));
    let (counted, poked) = (streams.clone(), adapter.clone());
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let (counted, poked) = (counted.clone(), poked.clone());
                async move {
                    // Every stream reaches the same position. The first ends at once; the
                    // second and third end once the harness was tried once and twice (the
                    // reconcile they started is replaced before it retries); the fourth
                    // stays open.
                    let n = counted.fetch_add(1, Ordering::SeqCst);
                    let first = futures_util::stream::once(async {
                        Ok::<_, std::convert::Infallible>(
                            "event: Cursor\ndata: {\"at\": 1700000000000}\n\n".to_string(),
                        )
                    });
                    let rest = futures_util::stream::unfold(true, move |go| {
                        let poked = poked.clone();
                        async move {
                            if !go {
                                return None;
                            }
                            loop {
                                if n == 0 || (n < 3 && poked.pokes.lock().unwrap().len() >= n) {
                                    return None;
                                }
                                tokio::time::sleep(Duration::from_millis(10)).await;
                                if n >= 3 {
                                    return Some((Ok(": keep-alive\n\n".to_string()), true));
                                }
                            }
                        }
                    });
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest)),
                    )
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(|| async {
                // Slow enough that a reconcile retrying after a failed notice is replaced
                // while it asks.
                tokio::time::sleep(Duration::from_millis(300)).await;
                (
                    [("content-type", "application/json")],
                    r#"{"wake": true, "count": 1, "newer": 1, "held": 0,
                        "cursor": "0190f2a0-0000-7000-8000-000000000001"}"#,
                )
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    wait_for("the open stream", || streams.load(Ordering::SeqCst) >= 4).await;
    wait_for("a notice that reaches the harness", || {
        adapter.pokes.lock().unwrap().len() >= 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    looped.abort();
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 3, "none after the one sent: {pokes:?}");
}

// A notice for waking mail beside held mail announced the newest message, but not the
// held mail: when a reconnect at the same position finds that mail released (the same
// newest message, now all of it waking), it is announced, not taken as already told.
#[tokio::test]
async fn held_mail_released_after_a_reconnect_at_the_same_position_is_announced() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let adapter = recording();
    let streams = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(AtomicUsize::new(0));
    let (counted, poked, answered) = (streams.clone(), adapter.clone(), asked.clone());
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let (counted, poked) = (counted.clone(), poked.clone());
                async move {
                    // Every stream reaches the same position. The first ends at once, the
                    // second once the first notice went out (its reconcile is replaced
                    // while it asks again); the third stays open.
                    let n = counted.fetch_add(1, Ordering::SeqCst);
                    let first = futures_util::stream::once(async {
                        Ok::<_, std::convert::Infallible>(
                            "event: Cursor\ndata: {\"at\": 1700000000000}\n\n".to_string(),
                        )
                    });
                    let rest = futures_util::stream::unfold((), move |()| {
                        let poked = poked.clone();
                        async move {
                            loop {
                                if n == 0 || (n == 1 && !poked.pokes.lock().unwrap().is_empty()) {
                                    return None;
                                }
                                tokio::time::sleep(Duration::from_millis(10)).await;
                                if n >= 2 {
                                    return Some((Ok(": keep-alive\n\n".to_string()), ()));
                                }
                            }
                        }
                    });
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest)),
                    )
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(move || {
                let answered = answered.clone();
                async move {
                    // Slow enough that the first reconcile's next question is overtaken.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    // First one waking message beside one held (the newest); then both wake.
                    let body = if answered.fetch_add(1, Ordering::SeqCst) == 0 {
                        r#"{"wake": true, "count": 1, "newer": 2, "held": 1,
                            "cursor": "0190f2a0-0000-7000-8000-000000000002"}"#
                    } else {
                        r#"{"wake": true, "count": 2, "newer": 2, "held": 0,
                            "cursor": "0190f2a0-0000-7000-8000-000000000002"}"#
                    };
                    ([("content-type", "application/json")], body)
                }
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    wait_for("the open stream", || streams.load(Ordering::SeqCst) >= 3).await;
    wait_for("the released mail's notice", || {
        adapter.pokes.lock().unwrap().len() >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    looped.abort();
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 2, "{pokes:?}");
    assert!(pokes[0].contains("1 unread Axle message is"), "{pokes:?}");
    assert!(pokes[1].contains("2 unread Axle messages are"), "{pokes:?}");
}

// Mail held from an earlier reconcile (still asking when the stream reconnected) is
// carried by the next one: a mail wake the next stream delivers before its first `Cursor`
// does not narrow the question past that held mail, which is asked about until it wakes.
#[tokio::test]
async fn held_mail_carried_from_an_earlier_reconcile_is_not_narrowed_away() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let session = axle::domain::SessionId::new();
    let base = unix_ms_now() - 60_000;
    let held_ms = base + 500;
    let made_ms = base + 2_000;
    let wake = serde_json::json!({
        "session": session, "task": null, "trigger": "direct_message",
        "text": "mail wake", "steer_ok": false,
        "id": format!(
            "wake-{}",
            uuid::Builder::from_unix_timestamp_millis(made_ms, &[7; 10]).into_uuid()
        ),
    })
    .to_string();
    let afters: Arc<Mutex<Vec<String>>> = Arc::default();
    let asked = Arc::new(AtomicUsize::new(0));
    let streams = Arc::new(AtomicUsize::new(0));
    let (counted, seen_asks) = (streams.clone(), asked.clone());
    let (recorded, counter) = (afters.clone(), asked.clone());
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let (counted, seen_asks, wake) = (counted.clone(), seen_asks.clone(), wake.clone());
                async move {
                    // 1: a position, then ends. 2: a later position (its reconcile finds
                    // the mail held), ending once that was asked. 3: the mail wake, then a
                    // later position, and stays open.
                    let n = counted.fetch_add(1, Ordering::SeqCst);
                    let head = match n {
                        0 => format!("event: Cursor\ndata: {{\"at\": {base}}}\n\n"),
                        1 => format!("event: Cursor\ndata: {{\"at\": {}}}\n\n", base + 1_000),
                        _ => format!(
                            "event: WakeRequested\ndata: {wake}\n\n\
                             event: Cursor\ndata: {{\"at\": {}}}\n\n",
                            base + 3_000
                        ),
                    };
                    let first = futures_util::stream::once(async move {
                        Ok::<_, std::convert::Infallible>(head)
                    });
                    let rest = futures_util::stream::unfold((), move |()| {
                        let seen_asks = seen_asks.clone();
                        async move {
                            loop {
                                if n == 0 || (n == 1 && seen_asks.load(Ordering::SeqCst) >= 1) {
                                    return None;
                                }
                                tokio::time::sleep(Duration::from_millis(10)).await;
                                if n >= 2 {
                                    return Some((Ok(": keep-alive\n\n".to_string()), ()));
                                }
                            }
                        }
                    });
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest)),
                    )
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(move |axum::Json(body): axum::Json<Value>| {
                let (recorded, counter) = (recorded.clone(), counter.clone());
                async move {
                    let after = body["after"].as_str().unwrap_or_default().to_string();
                    let after_ms = after.parse::<uuid::Uuid>().map(|u| uuid_ms(&u)).ok();
                    recorded.lock().unwrap().push(after);
                    counter.fetch_add(1, Ordering::SeqCst);
                    // The held mail (at `held_ms`) is still held, while it is asked about.
                    (
                        [("content-type", "application/json")],
                        if after_ms.is_some_and(|a| a < held_ms) {
                            r#"{"wake": false, "count": 0, "newer": 1, "held": 1, "cursor": null}"#
                        } else {
                            r#"{"wake": false, "count": 0, "newer": 0, "held": 0, "cursor": null}"#
                        },
                    )
                }
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    cfg.session_id = session;
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    wait_for("the mail wake", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    let delivered_at = asked.load(Ordering::SeqCst);
    wait_for("the next reconcile's questions", || {
        asked.load(Ordering::SeqCst) >= delivered_at + 5
    })
    .await;
    looped.abort();
    let afters = afters.lock().unwrap().clone();
    let past_held = afters
        .iter()
        .filter(|a| {
            a.parse::<uuid::Uuid>()
                .map_or(true, |u| uuid_ms(&u) >= held_ms)
        })
        .count();
    assert_eq!(past_held, 0, "every question still covers the held mail");
    assert_eq!(
        streams.load(Ordering::SeqCst),
        3,
        "on the third, open stream"
    );
}

// A mail wake from a server that gives no ids cannot be followed (it may have failed or
// been held): it narrows nothing and settles nothing, so the reconcile still asks and
// announces the mail.
#[tokio::test]
async fn a_mail_wake_without_an_id_does_not_settle_the_reconcile() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    let session = axle::domain::SessionId::new();
    let wake = serde_json::json!({
        "session": session, "task": null, "trigger": "direct_message",
        "text": "mail wake", "steer_ok": false,
    })
    .to_string();
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let wake = wake.clone();
                async move {
                    let first = futures_util::stream::once(async move {
                        Ok::<_, std::convert::Infallible>(format!(
                            "event: WakeRequested\ndata: {wake}\n\n\
                             event: Cursor\ndata: {{\"at\": 1700000000000}}\n\n"
                        ))
                    });
                    let rest = futures_util::stream::unfold((), |()| async {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Some((Ok(": keep-alive\n\n".to_string()), ()))
                    });
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest)),
                    )
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(|| async {
                (
                    [("content-type", "application/json")],
                    r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#,
                )
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    cfg.session_id = session;
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(
        resumed_at(cfg, unix_ms_now()),
        adapter.clone(),
        session,
    ));
    wait_for("the reconcile notice", || {
        adapter.pokes.lock().unwrap().len() >= 2
    })
    .await;
    looped.abort();
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes[0], "mail wake");
    assert!(pokes[1].contains("unread"), "{pokes:?}");
}

/// The UUIDv7 time of `id` (Unix ms).
fn uuid_ms(id: &uuid::Uuid) -> u64 {
    let (secs, nanos) = id.get_timestamp().unwrap().to_unix();
    secs * 1000 + u64::from(nanos / 1_000_000)
}

/// A server whose stream hands over one mail wake (id `wake-<UUIDv7 at made_ms>`, the
/// server's clock) before its first `Cursor` (at `cursor_ms`). `/v1/wake/result` takes
/// `result_delay`; `/v1/wake/pending` records each `after` and answers one waking message
/// when `after` is older than the mail (at `mail_ms`, server Unix ms; with
/// `mail_during_result`, set to just after the result request arrives instead).
struct CoveringWake {
    server: String,
    afters: Arc<Mutex<Vec<String>>>,
}

async fn covering_wake_server(
    session: axle::domain::SessionId,
    made_ms: u64,
    cursor_ms: u64,
    result_delay: Duration,
    mail_ms: Option<u64>,
    mail_during_result: bool,
) -> CoveringWake {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    let afters: Arc<Mutex<Vec<String>>> = Arc::default();
    let mail = Arc::new(Mutex::new(mail_ms));
    let wake_id = format!(
        "wake-{}",
        uuid::Builder::from_unix_timestamp_millis(made_ms, &[7; 10]).into_uuid()
    );
    let wake = serde_json::json!({
        "session": session, "task": null, "trigger": "direct_message",
        "text": "mail wake", "steer_ok": false, "id": wake_id,
    })
    .to_string();
    let (seen, asked_mail, result_mail) = (afters.clone(), mail.clone(), mail.clone());
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let wake = wake.clone();
                async move {
                    let first = futures_util::stream::once(async move {
                        Ok::<_, std::convert::Infallible>(format!(
                            "event: WakeRequested\ndata: {wake}\n\n"
                        ))
                    });
                    let rest = futures_util::stream::unfold(0u32, move |n| async move {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let line = if n == 0 {
                            format!("event: Cursor\ndata: {{\"at\": {cursor_ms}}}\n\n")
                        } else {
                            ": keep-alive\n\n".to_string()
                        };
                        Some((Ok(line), n + 1))
                    });
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest)),
                    )
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(move |axum::Json(body): axum::Json<Value>| {
                let (seen, mail) = (seen.clone(), asked_mail.clone());
                async move {
                    let after = body["after"].as_str().unwrap_or_default().to_string();
                    let after_ms = after.parse::<uuid::Uuid>().map(|u| uuid_ms(&u)).ok();
                    seen.lock().unwrap().push(after);
                    let newer = matches!(
                        (after_ms, *mail.lock().unwrap()),
                        (Some(a), Some(m)) if a < m
                    );
                    (
                        [("content-type", "application/json")],
                        if newer {
                            r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#
                        } else {
                            r#"{"wake": false, "count": 0, "newer": 0, "held": 0, "cursor": null}"#
                        },
                    )
                }
            }),
        )
        .route(
            "/v1/wake/result",
            post(move || {
                let mail = result_mail.clone();
                async move {
                    if mail_during_result {
                        // Mail sent after the harness had the wake, while its result is
                        // still being reported.
                        *mail.lock().unwrap() = Some(unix_ms_now() + 20);
                    }
                    tokio::time::sleep(result_delay).await;
                    StatusCode::NO_CONTENT
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    CoveringWake { server, afters }
}

// A mail wake that reached the harness before the first `Cursor` covers the mail sent
// until then, not what comes after: the reconcile still asks, from when the server made
// that wake (not from 10 minutes before the old position).
#[tokio::test]
async fn a_delivered_mail_wake_narrows_the_reconcile_to_after_its_delivery() {
    let session = axle::domain::SessionId::new();
    let started = unix_ms_now();
    let made = started + 1_000;
    let fake = covering_wake_server(session, made, started, Duration::ZERO, None, false).await;
    let mut cfg = wake_config(&fake.server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    cfg.session_id = session;
    let bridge = resumed_at(cfg, started);
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the reconcile's question", || {
        !fake.afters.lock().unwrap().is_empty()
    })
    .await;
    looped.abort();
    assert_eq!(*adapter.pokes.lock().unwrap(), ["mail wake".to_string()]);
    let after: uuid::Uuid = fake.afters.lock().unwrap()[0].parse().unwrap();
    assert_eq!(
        uuid_ms(&after),
        made,
        "asked from when the server made the wake"
    );
}

// A bridge whose clock runs an hour ahead of the server's: the reconcile after a covering
// wake still asks from the server's time, so mail sent after the delivery is announced.
#[tokio::test]
async fn a_bridge_clock_ahead_of_the_server_still_recovers_mail_after_the_delivery() {
    let session = axle::domain::SessionId::new();
    let server_now = unix_ms_now() - 3_600_000;
    let fake = covering_wake_server(
        session,
        server_now,
        server_now,
        Duration::ZERO,
        Some(server_now + 1_000),
        false,
    )
    .await;
    let mut cfg = wake_config(&fake.server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    cfg.session_id = session;
    let bridge = resumed_at(cfg, server_now);
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the reconcile notice", || {
        adapter.pokes.lock().unwrap().len() >= 2
    })
    .await;
    looped.abort();
    let after: uuid::Uuid = fake.afters.lock().unwrap()[0].parse().unwrap();
    assert!(
        uuid_ms(&after) <= server_now,
        "asked from the server's clock, not the bridge's"
    );
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes[0], "mail wake");
    assert!(
        pokes[1].contains("unread"),
        "the mail is announced: {pokes:?}"
    );
}

/// A server whose one held-open stream sends `events` (SSE frames, in order, 50 ms apart)
/// and then keep-alives; `/v1/wake/pending` answers one waking message while `after` is
/// older than the mail (at `mail_ms`). Counts the streams and the reconcile requests.
async fn lagged_server(
    events: Vec<String>,
    mail_ms: u64,
    streams: Arc<std::sync::atomic::AtomicUsize>,
    asked: Arc<std::sync::atomic::AtomicUsize>,
) -> String {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use std::sync::atomic::Ordering;
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                streams.fetch_add(1, Ordering::SeqCst);
                let events = events.clone();
                async move {
                    let body = futures_util::stream::unfold(0usize, move |n| {
                        let frame = events.get(n).cloned();
                        async move {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            let line = frame.unwrap_or_else(|| ": keep-alive\n\n".to_string());
                            Some((Ok::<_, std::convert::Infallible>(line), n + 1))
                        }
                    });
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(body),
                    )
                }
            }),
        )
        .route(
            "/v1/wake/pending",
            post(move |axum::Json(body): axum::Json<Value>| async move {
                asked.fetch_add(1, Ordering::SeqCst);
                let after = body["after"]
                    .as_str()
                    .and_then(|a| a.parse::<uuid::Uuid>().ok());
                let newer = after.is_some_and(|a| uuid_ms(&a) < mail_ms);
                (
                    [("content-type", "application/json")],
                    if newer {
                        r#"{"wake": true, "count": 1, "newer": 1, "held": 0, "cursor": null}"#
                    } else {
                        r#"{"wake": false, "count": 0, "newer": 0, "held": 0, "cursor": null}"#
                    },
                )
            }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

// A `Lagged` frame (the server dropped events, a wake among them) reconciles at once on the
// open stream: the missed mail is announced once, and a second `Lagged` at the same
// position does not announce it again.
#[tokio::test]
async fn a_lagged_stream_reconciles_and_announces_missed_mail_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let now = unix_ms_now();
    let events = vec![
        format!("event: Cursor\ndata: {{\"at\": {now}}}\n\n"),
        "event: Lagged\ndata: 3\n\n".to_string(),
        "event: Lagged\ndata: 1\n\n".to_string(),
    ];
    let server = lagged_server(events, now - 1_000, streams.clone(), asked.clone()).await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    wait_for("both reconciles", || asked.load(Ordering::SeqCst) >= 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    looped.abort();
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes.len(), 1, "{pokes:?}");
    assert!(pokes[0].contains("1 unread Axle message"), "{pokes:?}");
    assert_eq!(streams.load(Ordering::SeqCst), 1, "no reconnect needed");
}

// A mail wake that arrived live before the `Lagged` covers its mail: the reconcile asks
// only from when the server made that wake, so the mail is not announced twice.
#[tokio::test]
async fn a_live_mail_wake_before_a_lag_is_not_announced_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (streams, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let now = unix_ms_now();
    let session = axle::domain::SessionId::new();
    let wake = serde_json::json!({
        "session": session, "task": null, "trigger": "direct_message",
        "text": "mail wake", "steer_ok": false,
        "id": format!("wake-{}", uuid::Builder::from_unix_timestamp_millis(now - 500, &[7; 10]).into_uuid()),
    });
    let events = vec![
        format!("event: Cursor\ndata: {{\"at\": {now}}}\n\n"),
        format!("event: WakeRequested\ndata: {wake}\n\n"),
        "event: Lagged\ndata: 2\n\n".to_string(),
    ];
    let server = lagged_server(events, now - 1_000, streams.clone(), asked.clone()).await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    cfg.session_id = session;
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    wait_for("the reconcile", || asked.load(Ordering::SeqCst) >= 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    looped.abort();
    assert_eq!(*adapter.pokes.lock().unwrap(), ["mail wake".to_string()]);
    assert_eq!(streams.load(Ordering::SeqCst), 1);
}

// A result report that takes a while: mail sent after the harness had the wake but before
// the report finished is still announced, as the reconcile does not ask from the end of
// the report.
#[tokio::test]
async fn a_slow_wake_result_does_not_hide_mail_sent_during_it() {
    let session = axle::domain::SessionId::new();
    let started = unix_ms_now();
    let fake = covering_wake_server(
        session,
        started,
        started,
        Duration::from_millis(600),
        None,
        true,
    )
    .await;
    let mut cfg = wake_config(&fake.server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    cfg.session_id = session;
    let bridge = resumed_at(cfg, started);
    let adapter = recording();
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the reconcile notice", || {
        adapter.pokes.lock().unwrap().len() >= 2
    })
    .await;
    looped.abort();
    let pokes = adapter.pokes.lock().unwrap().clone();
    assert_eq!(pokes[0], "mail wake");
    assert!(
        pokes[1].contains("unread"),
        "the mail is announced: {pokes:?}"
    );
}

// A replayed mail wake cancelled before the first `Cursor` covers nothing: the reconcile
// still runs and announces the mail.
store_matrix!(
    a_cancelled_replayed_mail_wake_does_not_skip_the_reconcile,
    |store: Arc<dyn Store>| async move {
        let state = test_state(store);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);

        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;
        let before = unix_ms_now() - 1_000;
        human_mail(
            &state,
            axle::domain::Address::Session(session),
            "in the gap",
        )
        .await;
        // The cancel comes first, so it wins over the wake whatever the adapter's speed (a
        // wake that reached the harness before its cancel did cover the mail).
        for event in [
            Event::WakeCancelled {
                session,
                id: "wake-mail".into(),
            },
            Event::WakeRequested {
                session,
                task: None,
                trigger: WakeTrigger::DirectMessage,
                text: "mail wake".into(),
                steer_ok: false,
                id: Some("wake-mail".into()),
                model: None,
            },
        ] {
            state.bus.publish(event).await.unwrap();
        }
        let bridge = resumed_at(cfg, before);
        let adapter = recording();
        let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));

        wait_for("the reconcile's wake", || {
            adapter
                .pokes
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains("unread Axle message"))
        })
        .await;
        assert!(
            !adapter
                .pokes
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == "mail wake"),
            "the cancelled wake is never delivered"
        );
        looped.abort();
    }
);

// A replay longer than one page is sent whole, page by page, then `ReplayDone`, then the
// live events on the same stream; the session comes from the `X-Axl-Session` header.
store_matrix!(a_long_replay_is_paged_and_then_marked_done, |store: Arc<
    dyn Store,
>| async move {
    let state = test_state(store);
    let token = state.auth.create("wake").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let _srv = serve(state.clone(), listener);
    let cfg = wake_config(&server, &token);
    register(&server, &token, &cfg).await;
    let session = cfg.session_id;
    for i in 0..1200 {
        state
            .bus
            .publish(Event::WakeRequested {
                session,
                task: None,
                trigger: WakeTrigger::HumanPost,
                text: format!("w{i}"),
                steer_ok: false,
                id: Some(format!("wake-{i}")),
                model: None,
            })
            .await
            .unwrap();
    }
    let mut res = reqwest::Client::new()
        .get(format!("{server}/v1/events?replay_ms=60000"))
        .bearer_auth(&token)
        .header("x-axl-session", session.to_string())
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{}", res.status());
    let mut parser = axle::bridge::sse::SseParser::default();
    let mut wakes = 0;
    let mut texts = Vec::new();
    let done = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(chunk) = res.chunk().await.unwrap() {
            for (event, data) in parser.push(&chunk) {
                match event.as_str() {
                    "WakeRequested" => {
                        wakes += 1;
                        let v: Value = serde_json::from_str(&data).unwrap();
                        texts.push(v["text"].as_str().unwrap().to_string());
                    }
                    "ReplayDone" => return true,
                    _ => {}
                }
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(done);
    assert_eq!(wakes, 1200);
    let want: Vec<String> = (0..1200).map(|i| format!("w{i}")).collect();
    assert_eq!(texts, want, "every page, in order, once");

    // After the replay the same stream carries live events: none is lost behind it.
    state
        .bus
        .publish(Event::WakeRequested {
            session,
            task: None,
            trigger: WakeTrigger::HumanPost,
            text: "live".into(),
            steer_ok: false,
            id: Some("wake-live".into()),
            model: None,
        })
        .await
        .unwrap();
    let live = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = res.chunk().await.unwrap() {
            for (event, data) in parser.push(&chunk) {
                if event == "WakeRequested" {
                    return data;
                }
            }
        }
        String::new()
    })
    .await
    .unwrap();
    assert!(live.contains("wake-live"), "{live}");
});

/// The events of one `/v1/events` stream, as (name, data), until `until` names one or 10 s
/// pass.
async fn read_events(res: &mut reqwest::Response, until: &str) -> Vec<(String, String)> {
    let mut parser = axle::bridge::sse::SseParser::default();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = res.chunk().await.unwrap() {
            for (event, data) in parser.push(&chunk) {
                let done = event == until;
                out.push((event, data));
                if done {
                    return;
                }
            }
        }
    })
    .await;
    out
}

/// A `/v1/events` request for `session`, named by its header, with `query`.
async fn open_stream(
    server: &str,
    token: &str,
    session: axle::domain::SessionId,
    query: &str,
) -> reqwest::Response {
    let res = reqwest::Client::new()
        .get(format!("{server}/v1/events{query}"))
        .bearer_auth(token)
        .header("x-axl-session", session.to_string())
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "{}", res.status());
    res
}

// A replay from the stream's last position (its `Cursor`) is counted by the server's clock
// from that position, so a request that takes longer than any allowance to arrive still
// gets the events published early in the gap; a window counted back from when the request
// arrives does not.
store_matrix!(
    a_slow_replay_request_still_gets_the_whole_gap,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(axle::clock::TestClock::new(time::OffsetDateTime::now_utc()));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            _ => None,
        })
        .unwrap();
        let state = AppState::new(store, clock.clone(), config);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);
        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;

        // The old listener's stream: its position is the last thing it read.
        let mut res = open_stream(&server, &token, session, "").await;
        let seen = read_events(&mut res, "Cursor").await;
        let cursor: Value = serde_json::from_str(&seen.last().unwrap().1).unwrap();
        let at = cursor["at"].as_u64().unwrap();
        drop(res);

        // Published one second into the gap; the new listener's request then takes 5 s.
        clock.advance(time::Duration::seconds(1));
        state
            .bus
            .publish(Event::WakeRequested {
                session,
                task: None,
                trigger: WakeTrigger::HumanPost,
                text: "early in the gap".into(),
                steer_ok: false,
                id: Some("wake-gap".into()),
                model: None,
            })
            .await
            .unwrap();
        clock.advance(time::Duration::seconds(5));

        // The old way: the client's window (its own gap plus a 2 s allowance) counted back from
        // when the server reads the request misses it.
        let mut res = open_stream(&server, &token, session, "?replay_ms=3000").await;
        let old = read_events(&mut res, "ReplayDone").await;
        assert!(
            !old.iter().any(|(e, _)| e == "WakeRequested"),
            "the window misses it: {old:?}"
        );
        drop(res);

        let mut res = open_stream(&server, &token, session, &format!("?replay_from={at}")).await;
        let got = read_events(&mut res, "Cursor").await;
        let names: Vec<&str> = got.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(names, ["WakeRequested", "ReplayDone", "Cursor"], "{got:?}");
        assert!(got[0].1.contains("wake-gap"));
        let next: Value = serde_json::from_str(&got[2].1).unwrap();
        assert!(
            next["at"].as_u64().unwrap() >= at + 6000,
            "a fresh position: {got:?}"
        );
    }
);

// An event stamped before a position but written to the outbox after it (a slow commit:
// the SQLite write lock held past the allowance) is still replayed from the client's
// position: no position is issued while a publish is under way, so the client's last one
// stays before the event's time.
store_matrix!(
    a_slow_outbox_write_is_never_stamped_before_a_position,
    |store: Arc<dyn Store>| async move {
        use common::pausing_store::PausingStore;

        let paused_store = PausingStore::new(store);
        let clock = Arc::new(axle::clock::TestClock::new(time::OffsetDateTime::now_utc()));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            _ => None,
        })
        .unwrap();
        let state = AppState::new(paused_store.clone(), clock.clone(), config);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);
        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;

        // The client's position before the event.
        let mut res = open_stream(&server, &token, session, "").await;
        let seen = read_events(&mut res, "Cursor").await;
        let at: u64 = serde_json::from_str::<Value>(&seen.last().unwrap().1).unwrap()["at"]
            .as_u64()
            .unwrap();
        drop(res);

        // A publish stamped one second later whose outbox write is held.
        clock.advance(time::Duration::seconds(1));
        let mut held = paused_store.pause_at("insert_outbox");
        let publishing = {
            let bus = state.bus.clone();
            tokio::spawn(async move {
                bus.publish(Event::WakeRequested {
                    session,
                    task: None,
                    trigger: WakeTrigger::HumanPost,
                    text: "written late".into(),
                    steer_ok: false,
                    id: Some("wake-late".into()),
                    model: None,
                })
                .await
                .unwrap();
            })
        };
        held.reached().await;
        // Held well past the 2 s allowance while a stream opens: it gives no position.
        clock.advance(time::Duration::seconds(10));
        let mut res = open_stream(&server, &token, session, "").await;
        let early = tokio::time::timeout(Duration::from_millis(500), res.chunk()).await;
        let early = match early {
            Ok(Ok(Some(chunk))) => String::from_utf8_lossy(&chunk).to_string(),
            _ => String::new(),
        };
        assert!(
            !early.contains("Cursor"),
            "no position while a publish is under way: {early}"
        );
        drop(res);

        // The write commits; the client asks from the last position it has.
        held.resume();
        publishing.await.unwrap();
        let mut res = open_stream(&server, &token, session, &format!("?replay_from={at}")).await;
        let got = read_events(&mut res, "ReplayDone").await;
        assert!(
            got.iter()
                .any(|(e, d)| e == "WakeRequested" && d.contains("wake-late")),
            "replayed: {got:?}"
        );

        // Settled again: a new stream gets a position at once.
        let mut res = open_stream(&server, &token, session, "").await;
        let first = read_events(&mut res, "Cursor").await;
        assert_eq!(first.last().map(|(e, _)| e.as_str()), Some("Cursor"));
    }
);

// A position older than the outbox keeps is not replayed as if nothing were missing: the
// server says `ReplayGone`, so the client reconciles instead.
store_matrix!(a_position_past_retention_is_reported_gone, |store: Arc<
    dyn Store,
>| async move {
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        "AXL_OUTBOX_RETENTION_DAYS" => Some("1".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    let token = state.auth.create("wake").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let _srv = serve(state.clone(), listener);
    let cfg = wake_config(&server, &token);
    register(&server, &token, &cfg).await;
    let two_days_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 2 * 24 * 3600 * 1000;
    let mut res = open_stream(
        &server,
        &token,
        cfg.session_id,
        &format!("?replay_from={two_days_ago}"),
    )
    .await;
    let got = read_events(&mut res, "Cursor").await;
    let names: Vec<&str> = got.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(names, ["ReplayGone", "Cursor"], "{got:?}");
});

/// A fake `/v1/events` whose first stream answers a replay with `ReplayGone`, then idles;
/// later ones idle. Records each request's `replay_ms` (the switch's window).
async fn fake_gone_events(asked: Asked) -> String {
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};

    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(
                move |headers: HeaderMap,
                      Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    let n = {
                        let mut a = asked.lock().unwrap();
                        a.push((
                            q.get("replay_ms").cloned(),
                            q.get("session").cloned(),
                            headers
                                .get("x-axl-session")
                                .map(|v| v.to_str().unwrap().to_string()),
                        ));
                        a.len()
                    };
                    let body = if n == 1 {
                        "event: ReplayGone\ndata: {}\n\nevent: Cursor\ndata: {\"at\": 5}\n\n"
                    } else {
                        ": nothing new\n\n"
                    };
                    ([("content-type", "text/event-stream")], body)
                },
            ),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

// `ReplayGone` ends the replay for good (the bridge falls back to durable state: the inbox
// on the next turn) instead of asking for the same lost gap again. A reconnect after it
// replays only from the position the stream reached past it.
#[tokio::test]
async fn a_gone_replay_is_not_asked_for_again() {
    let asked: Asked = Arc::default();
    let server = fake_gone_events(asked.clone()).await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let adapter = Arc::new(Recording {
        steers: Mutex::default(),
        pokes: Mutex::default(),
        outcome: PokeOutcome::Sent,
    });
    let bridge = axle::bridge::Bridge::new(cfg.clone());
    let stopped = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    bridge.resume_listeners(Some(stopped), &[]);
    let looped = tokio::spawn(wake_loop(bridge, adapter, cfg.session_id));
    wait_for("a stream after the gone replay", || {
        asked.lock().unwrap().len() >= 3
    })
    .await;
    looped.abort();
    let asked = asked.lock().unwrap().clone();
    assert!(
        asked[0].0.is_some(),
        "the first asks for a replay: {asked:?}"
    );
    for (i, a) in asked.iter().enumerate().skip(1) {
        assert_eq!(a.0, None, "request {i}: no replay again: {asked:?}");
    }
}

/// A fake `/v1/events` whose first stream reaches a position and drops. The next stream
/// that asks for a replay from it gets the gap's wake, `ReplayDone`, and the same wake again
/// live (a replay overlapping the live stream); every other stream idles.
async fn fake_gap_events(asked: Asked) -> String {
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};

    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(
                move |headers: HeaderMap,
                      Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    let n = {
                        let mut a = asked.lock().unwrap();
                        a.push((
                            q.get("replay_from").cloned(),
                            q.get("replay_ms").cloned(),
                            Some(session_of(&headers)),
                        ));
                        a.len()
                    };
                    let data = serde_json::json!({
                        "session": session_of(&headers), "task": null, "trigger": "queue",
                        "text": "in the gap", "id": "wake-gap",
                    });
                    let wake = format!("event: WakeRequested\ndata: {data}\n\n");
                    let body = match (n, q.get("replay_from").map(String::as_str)) {
                        (1, _) => "event: Cursor\ndata: {\"at\": 1000}\n\n".to_string(),
                        (2, Some("1000")) => {
                            format!("{wake}event: ReplayDone\ndata: {{}}\n\n{wake}")
                        }
                        _ => ": nothing new\n\n".to_string(),
                    };
                    ([("content-type", "text/event-stream")], body)
                },
            ),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

// A stream that drops with no switch is followed by one that asks the server to replay
// from its last position: a wake published while no stream was open reaches the harness,
// once, also when the replay overlaps the live stream.
#[tokio::test]
async fn a_reconnect_replays_wakes_published_in_the_gap() {
    let asked: Asked = Arc::default();
    let server = fake_gap_events(asked.clone()).await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id;
    let adapter = recording();
    let bridge = axle::bridge::Bridge::new(cfg);
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
    wait_for("the gap's wake", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    wait_for("streams after the replay", || {
        asked.lock().unwrap().len() >= 4
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    looped.abort();
    assert_eq!(*adapter.pokes.lock().unwrap(), ["in the gap".to_string()]);
    let asked = asked.lock().unwrap().clone();
    assert_eq!(
        asked[0].0, None,
        "the first stream has nothing to replay: {asked:?}"
    );
    assert_eq!(
        asked[1].0.as_deref(),
        Some("1000"),
        "from the position: {asked:?}"
    );
    assert!(
        asked.iter().all(|a| a.1.is_none()),
        "never a window: {asked:?}"
    );
}

/// The session a bridge's `/v1/events` request names (its `X-Axl-Session` header).
fn session_of(h: &axum::http::HeaderMap) -> String {
    h.get("x-axl-session")
        .expect("the bridge names its session in a header")
        .to_str()
        .unwrap()
        .to_string()
}

/// What each `/v1/events` request asked: (`replay_ms`, `session` in the query, the
/// `X-Axl-Session` header).
type Asked = Arc<Mutex<Vec<(Option<String>, Option<String>, Option<String>)>>>;

/// A fake `/v1/events` for a resumed bridge: the first stream drops in the middle of its
/// replay (no `ReplayDone`), the second replays it all and ends with `ReplayDone`, and later
/// ones send nothing. Wake reports are accepted.
async fn fake_dropping_replay(asked: Asked) -> String {
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};

    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(
                move |headers: HeaderMap,
                      Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    let session = headers
                        .get("x-axl-session")
                        .map(|v| v.to_str().unwrap().to_string());
                    let n = {
                        let mut a = asked.lock().unwrap();
                        a.push((
                            q.get("replay_ms").cloned(),
                            q.get("session").cloned(),
                            session.clone(),
                        ));
                        a.len()
                    };
                    let s = session.or_else(|| q.get("session").cloned()).unwrap();
                    let wake = |id: &str, text: &str| {
                        let data = serde_json::json!({
                            "session": s, "task": null, "trigger": "queue",
                            "text": text, "id": id,
                        });
                        format!("event: WakeRequested\ndata: {data}\n\n")
                    };
                    let body = match n {
                        1 => wake("wake-1", "first"),
                        2 => format!(
                            "{}{}event: ReplayDone\ndata: {{}}\n\n",
                            wake("wake-1", "first"),
                            wake("wake-2", "second")
                        ),
                        _ => ": nothing new\n\n".to_string(),
                    };
                    ([("content-type", "text/event-stream")], body)
                },
            ),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

// A replay that drops before its `ReplayDone` is asked for again on the next stream; what
// the first one delivered is not delivered twice, and once it is complete no stream asks
// for it again. The replay names the session in a header, never in the URL.
#[tokio::test]
async fn a_replay_cut_off_midway_is_asked_for_again() {
    let asked: Asked = Arc::default();
    let server = fake_dropping_replay(asked.clone()).await;
    let cfg = wake_config(&server, "tok-1");
    let session = cfg.session_id;
    let adapter = Arc::new(Recording {
        steers: Mutex::default(),
        pokes: Mutex::default(),
        outcome: PokeOutcome::Sent,
    });
    let bridge = axle::bridge::Bridge::new(cfg);
    let stopped = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    bridge.resume_listeners(Some(stopped), &[]);
    let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));

    wait_for("both wakes", || adapter.pokes.lock().unwrap().len() >= 2).await;
    wait_for("a stream after the replay", || {
        asked.lock().unwrap().len() >= 4
    })
    .await;
    looped.abort();
    assert_eq!(
        *adapter.pokes.lock().unwrap(),
        ["first".to_string(), "second".to_string()]
    );
    let asked = asked.lock().unwrap().clone();
    for (i, (replay, query_session, header)) in asked.iter().enumerate() {
        if i < 2 {
            assert!(
                replay.is_some(),
                "stream {i} asks for the replay: {asked:?}"
            );
            assert_eq!(*query_session, None, "no session id in the URL");
            assert_eq!(header.as_deref(), Some(session.to_string().as_str()));
        } else {
            assert_eq!(
                *replay, None,
                "stream {i}: the replay was complete: {asked:?}"
            );
        }
    }
}

/// A fake `/v1/events` from before the `X-Axl-Session` header and the replay: it reads
/// only `?session=` and answers 400 without it, like the old `Query<SessionQuery>` (a
/// request that did name it would get one wake, then nothing).
async fn fake_old_events(asked: Asked) -> String {
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};

    let accepted = Arc::new(Mutex::new(0u32));
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(
                move |headers: HeaderMap,
                      Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    asked.lock().unwrap().push((
                        q.get("replay_ms").cloned(),
                        q.get("session").cloned(),
                        headers
                            .get("x-axl-session")
                            .map(|v| v.to_str().unwrap().to_string()),
                    ));
                    let Some(s) = q.get("session").cloned() else {
                        // axum's rejection of the old `Query<SessionQuery>`, word for word.
                        return (
                            StatusCode::BAD_REQUEST,
                            "Failed to deserialize query string: missing field `session`",
                        )
                            .into_response();
                    };
                    let n = {
                        let mut a = accepted.lock().unwrap();
                        *a += 1;
                        *a
                    };
                    let body = if n == 1 {
                        let data = serde_json::json!({
                            "session": s, "task": null, "trigger": "queue",
                            "text": "from an old server", "id": "wake-old",
                        });
                        format!("event: WakeRequested\ndata: {data}\n\n")
                    } else {
                        ": nothing new\n\n".to_string()
                    };
                    ([("content-type", "text/event-stream")], body).into_response()
                },
            ),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

// What an old server's `/v1/events` (and, before the header, its `/v1/session`,
// `/v1/project`, `/v1/leases`, `/v1/inbox/summary` and `/v1/tasks`) answered without
// `?session=` is axum's rejection of a `Query` with a required `session` field: the bridge
// and the hooks recognise exactly that text, so an axum upgrade that changes it shows up here.
#[tokio::test]
async fn an_old_servers_missing_session_rejection_is_recognised() {
    use axum::extract::Query;

    #[derive(serde::Deserialize)]
    struct OldSessionQuery {
        #[allow(dead_code)]
        session: axle::domain::SessionId,
    }
    let app = axum::Router::new().route(
        "/v1/session",
        axum::routing::get(|Query(_): Query<OldSessionQuery>| async { "ok" }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    let res = reqwest::Client::new()
        .get(format!("{server}/v1/session"))
        .header("x-axl-session", axle::domain::SessionId::new().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::BAD_REQUEST);
    let body = res.text().await.unwrap();
    assert!(
        axle::bridge::receiver::is_old_server_rejection(&body),
        "{body}"
    );
}

/// A fake `/v1/events` that answers every request 400 for a reason of its own.
async fn fake_bad_request_events(asked: Asked) -> String {
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;

    let app = axum::Router::new().route(
        "/v1/events",
        get(
            move |headers: HeaderMap,
                  Query(q): Query<std::collections::HashMap<String, String>>| async move {
                asked.lock().unwrap().push((
                    q.get("replay_ms").cloned(),
                    q.get("session").cloned(),
                    headers
                        .get("x-axl-session")
                        .map(|v| v.to_str().unwrap().to_string()),
                ));
                (StatusCode::BAD_REQUEST, "something else")
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

// A server from before the `X-Axl-Session` header answers the header alone with 400: the
// bridge stops subscribing to it for the rest of the process after that one request (no
// fail-and-retry loop), warns once that the server needs upgrading, and never puts the
// session id in a URL.
#[tokio::test]
async fn a_server_older_than_the_session_header_is_asked_once_then_left_alone() {
    let asked: Asked = Arc::default();
    let server = fake_old_events(asked.clone()).await;
    let mut cfg = wake_config(&server, "tok-1");
    // Reconnects would come fast: a retry loop would show within the window below.
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id.to_string();
    let adapter = Arc::new(Recording {
        steers: Mutex::default(),
        pokes: Mutex::default(),
        outcome: PokeOutcome::Sent,
    });
    let bridge = axle::bridge::Bridge::new(cfg.clone());
    // Resumed after a switch, so the stream asks for a replay too.
    let stopped = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    bridge.resume_listeners(Some(stopped), &[]);
    let looped = tokio::spawn(wake_loop(bridge.clone(), adapter.clone(), cfg.session_id));

    wait_for("the first request", || !asked.lock().unwrap().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !looped.is_finished(),
        "the listener waits, it does not exit"
    );
    looped.abort();
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "one request, then none: {asked:?}");
    let (replay, query, header) = &asked[0];
    assert!(replay.is_some(), "{asked:?}");
    assert_eq!(*query, None, "no session id in the URL");
    assert_eq!(header.as_deref(), Some(session.as_str()));
    let warnings = bridge.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("upgrade the server"), "{warnings:?}");
    assert!(adapter.pokes.lock().unwrap().is_empty());
}

// Any other 400 is not an old server's: the stream is retried as before (the replay is
// dropped), with no upgrade warning and no session id in a URL.
#[tokio::test]
async fn another_bad_request_is_retried_without_the_replay() {
    let asked: Asked = Arc::default();
    let server = fake_bad_request_events(asked.clone()).await;
    let mut cfg = wake_config(&server, "tok-1");
    cfg.heartbeat = Duration::from_millis(20);
    let session = cfg.session_id.to_string();
    let adapter = Arc::new(Recording {
        steers: Mutex::default(),
        pokes: Mutex::default(),
        outcome: PokeOutcome::Sent,
    });
    let bridge = axle::bridge::Bridge::new(cfg.clone());
    let stopped = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    bridge.resume_listeners(Some(stopped), &[]);
    let looped = tokio::spawn(wake_loop(bridge.clone(), adapter, cfg.session_id));
    wait_for("a retry", || asked.lock().unwrap().len() >= 3).await;
    looped.abort();
    let asked = asked.lock().unwrap().clone();
    assert!(
        asked[0].0.is_some(),
        "the first asks for the replay: {asked:?}"
    );
    for (i, (replay, query, header)) in asked.iter().enumerate() {
        if i > 0 {
            assert_eq!(*replay, None, "request {i}: {asked:?}");
        }
        assert_eq!(*query, None, "request {i}: no session id in the URL");
        assert_eq!(header.as_deref(), Some(session.as_str()));
    }
    assert!(bridge.warnings().is_empty());
}

// `axl watch` against a server from before the header fails at once with an error that says
// the server needs upgrading; any other 400 is reported as it is; a current server gets
// the header alone. None of them sees the session id in a URL.
#[tokio::test]
async fn a_watch_stream_asks_for_a_server_upgrade_from_an_old_server() {
    use axle::bridge::receiver::{ReceiverClient, Rejected};

    let session = axle::domain::SessionId::new();
    let me = Some(session.to_string());
    let http = reqwest::Client::new();
    let client_for = |server: &str| {
        ReceiverClient::new(
            server,
            "tok-1".into(),
            session,
            ReceiverClient::new_receiver_id(),
            reqwest::header::HeaderMap::new(),
        )
        .unwrap()
    };

    let asked: Asked = Arc::default();
    let client = client_for(&fake_old_events(asked.clone()).await);
    match client.events(&http).await {
        Err(Rejected::Other(why)) => assert!(why.contains("upgrade the server"), "{why}"),
        other => panic!("expected the upgrade error, got {other:?}"),
    }
    assert_eq!(*asked.lock().unwrap(), [(None, None, me.clone())]);

    let asked: Asked = Arc::default();
    let client = client_for(&fake_bad_request_events(asked.clone()).await);
    for _ in 0..2 {
        match client.events(&http).await {
            Err(Rejected::Other(why)) => {
                assert!(why.contains("something else"), "{why}");
                assert!(!why.contains("upgrade"), "{why}");
            }
            other => panic!("expected the server's own 400, got {other:?}"),
        }
    }
    assert_eq!(
        *asked.lock().unwrap(),
        [(None, None, me.clone()), (None, None, me.clone())]
    );

    let asked: Asked = Arc::default();
    let client = client_for(&fake_dropping_replay(asked.clone()).await);
    for _ in 0..2 {
        assert!(client.events(&http).await.unwrap().status().is_success());
    }
    assert_eq!(
        *asked.lock().unwrap(),
        [(None, None, me.clone()), (None, None, me.clone())]
    );
}

/// A fake `/v1/events` whose streams end by themselves (a server restart, as the bridge
/// sees it): the first connection ends at once, the second delivers a wake for the
/// session and ends, and `/v1/wake/result` reports are recorded.
async fn fake_restarting_events(connections: Arc<Mutex<u32>>, reports: Seen) -> String {
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};

    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move |h: axum::http::HeaderMap| async move {
                let q = session_of(&h);
                let n = {
                    let mut c = connections.lock().unwrap();
                    *c += 1;
                    *c
                };
                let body = if n == 1 {
                    ": hello\n\n".to_string()
                } else {
                    let data = serde_json::json!({
                        "session": q, "task": null,
                        "trigger": "queue", "text": "after restart",
                    });
                    format!("event: WakeRequested\ndata: {data}\n\n")
                };
                ([("content-type", "text/event-stream")], body)
            }),
        )
        .route(
            "/v1/wake/result",
            post(
                move |headers: HeaderMap, body: axum::Json<Value>| async move {
                    let auth = headers["authorization"].to_str().unwrap().to_string();
                    reports.lock().unwrap().push(("result", auth, body.0));
                    StatusCode::NO_CONTENT
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

#[tokio::test]
async fn bridge_survives_server_restart() {
    let connections = Arc::new(Mutex::new(0));
    let reports: Seen = Arc::default();
    let server = fake_restarting_events(connections.clone(), reports.clone()).await;
    let cfg = wake_config(&server, "tok-1");
    let session = cfg.session_id;
    let adapter = Arc::new(Recording {
        steers: Mutex::default(),
        pokes: Mutex::default(),
        outcome: PokeOutcome::Failed("boom".into()),
    });
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));

    wait_for("the poke after the stream dropped and reconnected", || {
        !adapter.pokes.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(
        *adapter.pokes.lock().unwrap(),
        ["after restart".to_string()]
    );
    assert!(*connections.lock().unwrap() >= 2);
    wait_for("the report", || !reports.lock().unwrap().is_empty()).await;
    let (_, auth, body) = reports.lock().unwrap()[0].clone();
    assert_eq!(auth, "Bearer tok-1");
    assert_eq!(body["session_id"], session.to_string());
    assert_eq!(body["outcome"], "failed");
    assert_eq!(body["detail"], "boom");
    looped.abort();
}

#[tokio::test]
async fn wake_result_rejects_other_token() {
    let (store, _file) = common::sqlite_store().await;
    let state = test_state(store);
    let owner = state.auth.create("owner").await.unwrap().1;
    let other = state.auth.create("other").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let _srv = serve(state, listener);
    let cfg = wake_config(&server, &owner);
    register(&server, &owner, &cfg).await;

    let post = |token: String, session: String| {
        let url = format!("{server}/v1/wake/result");
        async move {
            reqwest::Client::new()
                .post(url)
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "session_id": session, "task_id": null, "outcome": "sent", "detail": null,
                }))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(post(other, cfg.session_id.to_string()).await, 403);
    assert_eq!(post(owner.clone(), cfg.session_id.to_string()).await, 204);
    let unknown = axle::domain::SessionId::new().to_string();
    assert_eq!(post(owner.clone(), unknown).await, 404);

    // A task this session was never woken for (here: one that does not exist) is a 404,
    // never a 500 from the wake log's foreign key.
    let status = reqwest::Client::new()
        .post(format!("{server}/v1/wake/result"))
        .bearer_auth(owner)
        .json(&serde_json::json!({
            "session_id": cfg.session_id.to_string(),
            "task_id": axle::domain::TaskId::new().to_string(),
            "outcome": "failed", "detail": "forged",
        }))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(status, 404);
}

/// Holds every wake that may not steer until `release` is notified (a Codex turn that has
/// not ended), and records the order deliveries finish in.
struct Holding {
    release: tokio::sync::Notify,
    done: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl WakeAdapter for Holding {
    fn channel(&self) -> WakeChannel {
        WakeChannel::CodexAppServer
    }
    async fn check(&self) -> bool {
        true
    }
    async fn turn_state(&self) -> Option<TurnState> {
        None
    }
    async fn poke(&self, text: &str) -> PokeOutcome {
        self.done.lock().unwrap().push(text.to_string());
        PokeOutcome::Sent
    }
    async fn deliver(&self, d: &axle::bridge::wake::Delivery) -> PokeOutcome {
        if !d.steer_ok {
            self.release.notified().await;
        }
        self.poke(&d.text).await
    }
    fn deliver_timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

store_matrix!(
    steerable_wake_goes_ahead_of_one_waiting_for_idle,
    |store: Arc<dyn Store>| async move {
        let state = test_state(store);
        let token = state.auth.create("wake").await.unwrap().1;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let _srv = serve(state.clone(), listener);
        let cfg = wake_config(&server, &token);
        register(&server, &token, &cfg).await;
        let session = cfg.session_id;
        let adapter = Arc::new(Holding {
            release: tokio::sync::Notify::new(),
            done: Mutex::default(),
        });
        let bridge = axle::bridge::Bridge::new(cfg);
        let looped = tokio::spawn(wake_loop(bridge, adapter.clone(), session));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let wake = |trigger, text: &str, steer_ok| Event::WakeRequested {
            session,
            task: None,
            trigger,
            text: text.into(),
            steer_ok,
            id: None,
            model: None,
        };
        // Peer mail waits on the busy turn; then human mail arrives.
        state
            .bus
            .publish(wake(WakeTrigger::PeerPost, "peer", false))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        state
            .bus
            .publish(wake(WakeTrigger::HumanPost, "human", true))
            .await
            .unwrap();
        wait_for("the steer", || !adapter.done.lock().unwrap().is_empty()).await;
        assert_eq!(
            *adapter.done.lock().unwrap(),
            ["human"],
            "steered at once; the peer wake still waits"
        );
        adapter.release.notify_one();
        wait_for("the peer wake", || adapter.done.lock().unwrap().len() == 2).await;
        assert_eq!(*adapter.done.lock().unwrap(), ["human", "peer"]);
        looped.abort();
    }
);

/// Holds every wake that may not steer until the gate opens (a Codex turn that has not
/// ended); once open it stays open, so a duplicate held wake would also finish and show.
struct Gated {
    gate: tokio::sync::Semaphore,
    done: Mutex<Vec<String>>,
    delivered_ids: Mutex<Vec<String>>,
    cancelled: Mutex<Vec<String>>,
    started: tokio::sync::Notify,
    dropped: tokio::sync::Notify,
}

struct NotifyOnDrop<'a>(&'a tokio::sync::Notify);

impl Drop for NotifyOnDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait::async_trait]
impl WakeAdapter for Gated {
    fn channel(&self) -> WakeChannel {
        WakeChannel::CodexAppServer
    }
    async fn check(&self) -> bool {
        true
    }
    async fn turn_state(&self) -> Option<TurnState> {
        None
    }
    async fn poke(&self, text: &str) -> PokeOutcome {
        self.done.lock().unwrap().push(text.to_string());
        PokeOutcome::Sent
    }
    async fn deliver(&self, d: &axle::bridge::wake::Delivery) -> PokeOutcome {
        let _drop = NotifyOnDrop(&self.dropped);
        self.delivered_ids.lock().unwrap().push(d.id.clone());
        if !d.steer_ok {
            self.started.notify_one();
            let _open = self.gate.acquire().await.unwrap();
        }
        self.poke(&d.text).await
    }
    async fn cancel_delivery(&self, id: &str) -> Result<(), String> {
        self.cancelled.lock().unwrap().push(id.to_string());
        Ok(())
    }
    fn deliver_timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// One `WakeRequested` SSE frame for a fake `/v1/events`: `(id, text, steer_ok)`.
type FakeWake = (&'static str, &'static str, bool);

/// A fake `/v1/events` whose stream number `n` (from 1) sends the wakes in `streams[n - 1]`
/// and then drops; streams past the list stay open and silent. `/v1/wake/result` reports
/// are recorded.
async fn fake_dropping_events(
    streams: Vec<Vec<FakeWake>>,
    connections: Arc<Mutex<u32>>,
    reports: Seen,
) -> String {
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use futures_util::StreamExt as _;

    let streams = Arc::new(streams);
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move |h: axum::http::HeaderMap| async move {
                let q = session_of(&h);
                let n = {
                    let mut c = connections.lock().unwrap();
                    *c += 1;
                    *c as usize
                };
                let headers = [("content-type", "text/event-stream")];
                match streams.get(n - 1) {
                    Some(wakes) => {
                        let body: String = wakes
                            .iter()
                            .map(|(id, text, steer_ok)| {
                                let data = serde_json::json!({
                                    "session": q, "task": null,
                                    "trigger": "human_post", "text": text,
                                    "steer_ok": steer_ok, "id": id,
                                });
                                format!("event: WakeRequested\ndata: {data}\n\n")
                            })
                            .collect();
                        (headers, body).into_response()
                    }
                    None => {
                        let silent = futures_util::stream::once(async {
                            Ok::<_, std::convert::Infallible>(": hello\n\n".to_string())
                        })
                        .chain(futures_util::stream::pending());
                        (headers, axum::body::Body::from_stream(silent)).into_response()
                    }
                }
            }),
        )
        .route(
            "/v1/wake/result",
            post(
                move |headers: HeaderMap, body: axum::Json<Value>| async move {
                    let auth = headers["authorization"].to_str().unwrap().to_string();
                    reports.lock().unwrap().push(("result", auth, body.0));
                    StatusCode::NO_CONTENT
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

/// Starts a wake listener on a fake `/v1/events` serving `streams`, with a `Gated` adapter.
async fn gated_listener(
    streams: Vec<Vec<FakeWake>>,
) -> (
    Arc<Gated>,
    Arc<Mutex<u32>>,
    Seen,
    tokio::task::JoinHandle<()>,
) {
    let connections = Arc::new(Mutex::new(0));
    let reports: Seen = Arc::default();
    let server = fake_dropping_events(streams, connections.clone(), reports.clone()).await;
    let cfg = wake_config(&server, "tok-1");
    let session = cfg.session_id;
    let adapter = Arc::new(Gated {
        gate: tokio::sync::Semaphore::new(0),
        done: Mutex::default(),
        delivered_ids: Mutex::default(),
        cancelled: Mutex::default(),
        started: tokio::sync::Notify::new(),
        dropped: tokio::sync::Notify::new(),
    });
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    (adapter, connections, reports, looped)
}

async fn controlled_wake_server() -> (String, tokio::sync::mpsc::UnboundedSender<String>) {
    use axum::body::{Body, Bytes};
    use axum::http::{Response, StatusCode};
    use axum::routing::{get, post};

    let (frames, incoming) = tokio::sync::mpsc::unbounded_channel::<String>();
    let incoming = Arc::new(Mutex::new(Some(incoming)));
    let app = axum::Router::new()
        .route(
            "/v1/events",
            get(move || {
                let incoming = incoming.clone();
                async move {
                    let rx = incoming.lock().unwrap().take().unwrap();
                    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                        rx.recv().await.map(|frame| {
                            (
                                Ok::<Bytes, std::convert::Infallible>(Bytes::from(frame)),
                                rx,
                            )
                        })
                    });
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        )
        .route(
            "/v1/wake/validate",
            post(|| async { axum::Json(serde_json::json!({"valid": true})) }),
        )
        .route("/v1/wake/result", post(|| async { StatusCode::NO_CONTENT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    (url, frames)
}

#[tokio::test]
async fn cancelled_autonomy_wake_waiting_for_busy_codex_turn_never_starts() {
    let (server, frames) = controlled_wake_server().await;
    let cfg = wake_config(&server, "tok-1");
    let session = cfg.session_id;
    let adapter = Arc::new(Gated {
        gate: tokio::sync::Semaphore::new(0),
        done: Mutex::default(),
        delivered_ids: Mutex::default(),
        cancelled: Mutex::default(),
        started: tokio::sync::Notify::new(),
        dropped: tokio::sync::Notify::new(),
    });
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    let wake_id = format!("wake-{}", uuid::Uuid::now_v7());
    frames
        .send(format!(
            "event: AutonomyWakeRequested\ndata: {}\n\n",
            serde_json::json!({
                "session": session,
                "task": null,
                "trigger": "autonomy_pickup",
                "text": "autonomous task prompt",
                "steer_ok": false,
                "id": wake_id,
            })
        ))
        .unwrap();

    tokio::time::timeout(Duration::from_secs(2), adapter.started.notified())
        .await
        .expect("wake reached the busy-turn delivery gate");
    let wake = serde_json::json!({
        "session": session,
        "task": null,
        "trigger": "autonomy_pickup",
        "text": "autonomous task prompt",
        "steer_ok": false,
        "id": wake_id,
    });
    frames
        .send(format!(
            "event: WakeCancelled\ndata: {}\n\nevent: AutonomyWakeRequested\ndata: {wake}\n\n",
            serde_json::json!({"session": session, "id": wake_id})
        ))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), adapter.dropped.notified())
        .await
        .expect("cancellation drops the delivery waiting for the turn to end");
    assert!(adapter.cancelled.lock().unwrap().is_empty());

    adapter.gate.add_permits(1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(adapter.done.lock().unwrap().is_empty());
    looped.abort();
}

#[tokio::test]
async fn cancellation_before_wake_arrives_is_remembered() {
    let (server, frames) = controlled_wake_server().await;
    let cfg = wake_config(&server, "tok-1");
    let session = cfg.session_id;
    let adapter = Arc::new(Gated {
        gate: tokio::sync::Semaphore::new(0),
        done: Mutex::default(),
        delivered_ids: Mutex::default(),
        cancelled: Mutex::default(),
        started: tokio::sync::Notify::new(),
        dropped: tokio::sync::Notify::new(),
    });
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    let wake_id = format!("wake-{}", uuid::Uuid::now_v7());
    frames
        .send(format!(
            "event: WakeCancelled\ndata: {}\n\n",
            serde_json::json!({"session": session, "id": wake_id})
        ))
        .unwrap();
    frames
        .send(format!(
            "event: WakeRequested\ndata: {}\n\n",
            serde_json::json!({
                "session": session,
                "task": null,
                "trigger": "autonomy_pickup",
                "text": "cancelled before arrival",
                "steer_ok": false,
                "id": wake_id,
            })
        ))
        .unwrap();

    assert!(
        tokio::time::timeout(Duration::from_millis(200), adapter.started.notified())
            .await
            .is_err(),
        "a wake whose cancellation arrived first never enters delivery"
    );
    assert!(adapter.done.lock().unwrap().is_empty());
    looped.abort();
}

#[tokio::test]
async fn cancellation_after_delivery_reaches_harness_adapter() {
    let (server, frames) = controlled_wake_server().await;
    let cfg = wake_config(&server, "tok-1");
    let session = cfg.session_id;
    let adapter = Arc::new(Gated {
        gate: tokio::sync::Semaphore::new(0),
        done: Mutex::default(),
        delivered_ids: Mutex::default(),
        cancelled: Mutex::default(),
        started: tokio::sync::Notify::new(),
        dropped: tokio::sync::Notify::new(),
    });
    let looped = tokio::spawn(wake_loop(
        axle::bridge::Bridge::new(cfg),
        adapter.clone(),
        session,
    ));
    let wake_id = format!("wake-{}", uuid::Uuid::now_v7());
    frames
        .send(format!(
            "event: AutonomyWakeRequested\ndata: {}\n\n",
            serde_json::json!({
                "session": session,
                "task": null,
                "trigger": "autonomy_pickup",
                "text": "already handed to the harness",
                "steer_ok": true,
                "id": wake_id,
            })
        ))
        .unwrap();

    wait_for("the wake delivery", || {
        adapter
            .done
            .lock()
            .unwrap()
            .contains(&"already handed to the harness".to_string())
    })
    .await;
    assert_eq!(
        adapter.delivered_ids.lock().unwrap().as_slice(),
        std::slice::from_ref(&wake_id)
    );
    frames
        .send(format!(
            "event: WakeCancelled\ndata: {}\n\n",
            serde_json::json!({"session": session, "id": wake_id})
        ))
        .unwrap();
    wait_for("the late harness cancellation", || {
        adapter.cancelled.lock().unwrap().contains(&wake_id)
    })
    .await;
    assert_eq!(adapter.cancelled.lock().unwrap().as_slice(), &[wake_id]);
    looped.abort();
}

/// The stream drops while a wake is held waiting for idle: the bridge reconnects at once,
/// a new wake on the next stream is delivered without waiting for the held one, and the
/// held wake the server sends again (same id) is delivered once.
#[tokio::test]
async fn held_wake_does_not_delay_reconnect_or_deliver_twice() {
    let (adapter, connections, reports, looped) = gated_listener(vec![
        vec![("wake-1", "held", false)],
        vec![("wake-1", "held", false), ("wake-2", "fresh", true)],
    ])
    .await;

    wait_for("the new wake while the held one waits", || {
        !adapter.done.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(*adapter.done.lock().unwrap(), ["fresh"]);
    assert!(*connections.lock().unwrap() >= 2);
    wait_for("the new wake's report", || {
        reports.lock().unwrap().len() == 1
    })
    .await;

    // The turn ends: the held wake goes out, once, though the server sent it twice.
    adapter.gate.add_permits(100);
    wait_for("the held wake", || adapter.done.lock().unwrap().len() >= 2).await;
    wait_for("the held wake's report", || {
        reports.lock().unwrap().len() >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*adapter.done.lock().unwrap(), ["fresh", "held"]);
    assert_eq!(reports.lock().unwrap().len(), 2);
    looped.abort();
}

/// Two wake requests with the same text are two wakes: the second, sent while the first is
/// still held, is delivered too (successive human posts on one task read the same).
#[tokio::test]
async fn distinct_wakes_with_the_same_text_are_both_delivered() {
    let (adapter, _connections, reports, looped) = gated_listener(vec![vec![
        ("wake-1", "same text", false),
        ("wake-2", "same text", false),
        ("wake-3", "steer text", true),
        ("wake-4", "steer text", true),
    ]])
    .await;

    // Steers are not held: both go out while the idle lane waits.
    wait_for("both steers", || adapter.done.lock().unwrap().len() == 2).await;
    assert_eq!(*adapter.done.lock().unwrap(), ["steer text", "steer text"]);
    adapter.gate.add_permits(100);
    wait_for("both held wakes", || {
        adapter.done.lock().unwrap().len() == 4
    })
    .await;
    wait_for("four reports", || reports.lock().unwrap().len() == 4).await;
    assert_eq!(
        adapter.done.lock().unwrap()[2..],
        ["same text".to_string(), "same text".to_string()]
    );
    looped.abort();
}

#[tokio::test]
async fn bind_probe_answers_locally() {
    use axle::bridge::codex_binding::{PROBE_ANSWER, call_path, probe_params, read_meta};
    let home = TempDir::new();
    let work = TempDir::new();
    // The server is down and no `codex` is on PATH (never the machine's own daemon).
    let bridge = spawn_bridge_as(
        "codex",
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", "http://127.0.0.1:9"),
            ("PATH", "/nonexistent"),
        ],
    )
    .await;
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(session_file(&home.0)).unwrap()).unwrap();
    let session: axle::domain::SessionId = saved["session_id"].as_str().unwrap().parse().unwrap();
    let pid = std::process::id();

    // The probe is answered by the bridge itself: a forwarded call would be "unavailable".
    let probe = probe_params("019a-probe-thread");
    let mut params = CallToolRequestParams::new("whoami");
    let mut meta = rmcp::model::RequestMetaObject::new();
    for (k, v) in probe["_meta"].as_object().unwrap() {
        meta.insert(k.clone(), v.clone());
    }
    params.meta = Some(meta);
    let r = bridge.client.call_tool(params).await.unwrap();
    let text: String = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect();
    assert_ne!(r.is_error, Some(true), "{text}");
    assert_eq!(text, PROBE_ANSWER);
    // It recorded the thread as the bridge's own, and is not a call a PostToolUse matches.
    assert_eq!(
        read_meta(&home.0, pid, session).as_deref(),
        Some("019a-probe-thread")
    );
    assert!(!call_path(&home.0, pid, session).exists());

    // Without the flag, `whoami` is forwarded as always.
    let (is_error, text) = bridge.call("whoami").await;
    assert!(is_error);
    assert!(text.starts_with("axle unavailable:"), "{text}");
    assert!(call_path(&home.0, pid, session).exists());
    let (ok, _) = bridge.close().await;
    assert!(ok);
}

// ---------------------------------------------------------------- session handoff: drivers

const FAKE_HERDR: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >> "$d/argv.log"
case "$1 $2" in
  "pane get") cat "$d/pane.json"; exit 0 ;;
  "agent wait") exit 0 ;;
  "agent prompt") echo '{"result":{"type":"agent_prompted"}}'; exit 0 ;;
esac
exit 2
"#;

/// The Claude session id in `tests/fixtures/herdr_pane_get.txt`.
const PANE_SESSION: &str = "11111111-2222-4333-8444-555555555555";

/// A fake `/v1`: register and heartbeat (recorded) answer 200, the event stream sends one
/// `ResetRequested` (after `after`) for whichever session opens it (asking for `expect`), and
/// `/v1/handoff/reset` reports are recorded.
async fn reset_server(seen: Seen, expect: String, still_wanted: bool, after: Duration) -> String {
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::sse::{Event as Sse, KeepAlive};
    use axum::routing::{get, post};

    let record = |seen: &Seen, what: &'static str, body: Value| {
        seen.lock().unwrap().push((what, String::new(), body));
    };
    let (reg, beat, rep) = (seen.clone(), seen.clone(), seen.clone());
    let app = axum::Router::new()
        .route(
            "/v1/register",
            post(move |body: axum::Json<Value>| async move {
                record(&reg, "register", body.0);
                StatusCode::OK
            }),
        )
        .route(
            "/v1/heartbeat",
            post(move |body: axum::Json<Value>| async move {
                record(&beat, "heartbeat", body.0);
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({"unread": 0, "leases": []})),
                )
            }),
        )
        .route(
            "/v1/handoff/reset",
            post(move |body: axum::Json<Value>| async move {
                // The bridge's last check before typing: still wanted, or cancelled.
                if body.0["outcome"] == "ready" {
                    record(&rep, "ready", body.0);
                    return if still_wanted {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::CONFLICT
                    };
                }
                record(&rep, "reset", body.0);
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/v1/events",
            get(move |_h: HeaderMap| {
                let q = session_of(&_h);
                let expect = expect.clone();
                async move {
                    let data = serde_json::json!({
                        "session": q,
                        "handoff": "01a23300-0000-7000-8000-000000000001",
                        "driver": "herdr",
                        "expect": expect,
                        "id": "reset-1",
                    });
                    let first = futures_util::stream::once(async move {
                        tokio::time::sleep(after).await;
                        Ok::<_, std::convert::Infallible>(
                            Sse::default()
                                .event("ResetRequested")
                                .data(data.to_string()),
                        )
                    });
                    axum::response::Sse::new(futures_util::StreamExt::chain(
                        first,
                        futures_util::stream::pending(),
                    ))
                    .keep_alive(KeepAlive::default())
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

/// A bridge in herdr pane `w1:p9` (a fake herdr), against `reset_server`; returns what the
/// server saw and the fake's argv log once a reset report and a heartbeat arrived (each
/// within `wait_for`'s 10 s).
async fn reset_round(
    expect: String,
    still_wanted: bool,
) -> (Vec<(&'static str, String, Value)>, String) {
    let seen: Seen = Arc::default();
    let server = reset_server(seen.clone(), expect, still_wanted, Duration::ZERO).await;
    let home = TempDir::new();
    let work = TempDir::new();
    let bin_dir = home.0.join("herdr-bin");
    let herdr = common::fake_bin::fake_bin(&bin_dir, "herdr", FAKE_HERDR);
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/herdr_pane_get.txt"),
        bin_dir.join("pane.json"),
    )
    .unwrap();
    let bridge = spawn_bridge(
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_TOKEN", "tok-123"),
            ("AXL_PROJECT", "github.com/reyemtech/handoff"),
            ("AXL_HEARTBEAT_MS", "50"),
            ("HERDR_PANE_ID", "w1:p9"),
            ("HERDR_BIN_PATH", herdr.to_str().unwrap()),
        ],
    )
    .await;
    // The report and a heartbeat (which names the pane) are both in before the bridge
    // closes: the reset can come back before the first heartbeat went out.
    let has = |what: &'static str| {
        let seen = seen.clone();
        move || seen.lock().unwrap().iter().any(|(w, _, _)| *w == what)
    };
    wait_for("a reset report", has("reset")).await;
    wait_for("a heartbeat", has("heartbeat")).await;
    let (ok, stderr) = bridge.close().await;
    assert!(ok, "{stderr}");
    let argv = std::fs::read_to_string(bin_dir.join("argv.log")).unwrap_or_default();
    let log = seen.lock().unwrap().clone();
    (log, argv)
}

#[tokio::test]
async fn bridge_clears_a_verified_herdr_pane() {
    let (log, argv) = reset_round(axle::bridge::natives::hash_native(PANE_SESSION), true).await;
    // The stream opens for the driver although the test harness has no wake channel.
    let report = log
        .iter()
        .find(|(w, _, _)| *w == "reset")
        .map(|(_, _, b)| b.clone())
        .expect("a reset report");
    assert_eq!(report["outcome"], "sent", "{report}");
    assert_eq!(report["handoff_id"], "01a23300-0000-7000-8000-000000000001");
    assert!(
        argv.lines().any(|l| l == "agent prompt w1:p9 /clear"),
        "{argv}"
    );
    // The heartbeat names the pane and says the driver can run.
    let beat = log
        .iter()
        .find(|(w, _, _)| *w == "heartbeat")
        .map(|(_, _, b)| b.clone())
        .expect("a heartbeat");
    assert_eq!(beat["driver"]["driver"], "herdr", "{beat}");
    assert_eq!(beat["driver"]["pane_id"], "w1:p9");
    assert_eq!(beat["driver_usable"], true);
}

#[tokio::test]
async fn bridge_types_nothing_into_another_session() {
    let (log, argv) = reset_round(axle::bridge::natives::hash_native("someone-else"), true).await;
    let report = log
        .iter()
        .find(|(w, _, _)| *w == "reset")
        .map(|(_, _, b)| b.clone())
        .expect("a reset report");
    assert_eq!(report["outcome"], "refused", "{report}");
    assert!(
        report["detail"]
            .as_str()
            .unwrap()
            .contains("does not hold this session"),
        "{report}"
    );
    assert!(!argv.contains("agent prompt"), "{argv}");
}

#[tokio::test]
async fn bridge_types_nothing_after_a_cancel() {
    // The owner cancelled while the pane was being checked: the server answers the last
    // check with 409, so nothing is typed.
    let (log, argv) = reset_round(axle::bridge::natives::hash_native(PANE_SESSION), false).await;
    assert!(log.iter().any(|(w, _, _)| *w == "ready"), "{log:?}");
    let report = log
        .iter()
        .find(|(w, _, _)| *w == "reset")
        .map(|(_, _, b)| b.clone())
        .expect("a reset report");
    assert_eq!(report["outcome"], "refused", "{report}");
    assert!(!argv.contains("agent prompt"), "{argv}");
}

/// The pane's locator appears after the stream opened (SessionStart wrote `pane.json`
/// later): a reset that arrives on that same stream still runs through the driver.
#[tokio::test]
async fn bridge_resets_when_the_pane_locator_arrives_later() {
    let seen: Seen = Arc::default();
    let expect = axle::bridge::natives::hash_native(PANE_SESSION);
    let server = reset_server(seen.clone(), expect, true, Duration::from_millis(1500)).await;
    let home = TempDir::new();
    let bin_dir = home.0.join("herdr-bin");
    let herdr = common::fake_bin::fake_bin(&bin_dir, "herdr", FAKE_HERDR);
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/herdr_pane_get.txt"),
        bin_dir.join("pane.json"),
    )
    .unwrap();
    let env = Env::from_pairs([
        ("AXL_SERVER_URL", server.as_str()),
        ("AXL_TOKEN", "tok-123"),
        ("AXL_HEARTBEAT_MS", "50"),
        ("AXL_PROJECT", "github.com/reyemtech/handoff"),
        ("HOME", home.0.to_str().unwrap()),
    ]);
    let cfg = axle::bridge::Config::resolve("test-harness", Path::new("/"), &env);
    let session = cfg.session_id;
    let adapter = Arc::new(Recording {
        steers: Mutex::new(Vec::new()),
        pokes: Mutex::default(),
        outcome: PokeOutcome::Sent,
    });
    let looped = tokio::spawn(wake_loop(axle::bridge::Bridge::new(cfg), adapter, session));
    // The stream is open (with a usable wake channel) before the locator exists.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let locator = axle::bridge::drivers::Locator {
        driver: axle::domain::PaneDriver::Herdr,
        pane_id: "w1:p9".into(),
        bin: Some(herdr),
        socket: None,
    };
    let path = axle::bridge::drivers::pane_path(&home.0, std::os::unix::process::parent_id());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec(&locator).unwrap()).unwrap();

    wait_for("a reset report", || {
        seen.lock().unwrap().iter().any(|(w, _, _)| *w == "reset")
    })
    .await;
    let report = seen
        .lock()
        .unwrap()
        .iter()
        .find(|(w, _, _)| *w == "reset")
        .map(|(_, _, b)| b.clone())
        .unwrap();
    assert_eq!(report["outcome"], "sent", "{report}");
    let argv = std::fs::read_to_string(bin_dir.join("argv.log")).unwrap_or_default();
    assert!(
        argv.lines().any(|l| l == "agent prompt w1:p9 /clear"),
        "{argv}"
    );
    looped.abort();
}

/// One parent may start the bridges of several OpenHands conversations, so each OpenHands
/// bridge keys its session file by its own pid: both are found, and one exiting leaves the
/// other's file alone.
#[tokio::test]
async fn openhands_bridges_of_one_parent_keep_their_own_session_files() {
    let home = TempDir::new();
    let work = TempDir::new();
    let env = [
        ("HOME", home.0.to_str().unwrap()),
        ("AXL_SERVER_URL", "http://127.0.0.1:9"),
    ];
    let first_seen = std::time::SystemTime::now() - Duration::from_secs(5);
    let a = spawn_bridge_as("openhands", &work.0, &env).await;
    let b = spawn_bridge_as("openhands", &work.0, &env).await;
    let file_of = |pid: u32| axle::bridge::session_file::path(&home.0, pid);
    let (pa, pb) = (a.child.id().unwrap(), b.child.id().unwrap());
    let ws = std::fs::canonicalize(&work.0)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for pid in [pa, pb] {
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(file_of(pid)).unwrap()).unwrap();
        assert_eq!(saved["harness"], "openhands");
        assert_eq!(saved["workspace"], ws.as_str());
    }
    assert!(!session_file(&home.0).exists(), "keyed by the parent's pid");
    let keys = axle::hook::OpenhandsKeys {
        conversation: "conv-1".into(),
        workspaces: vec![ws.clone()],
        first_seen,
    };
    // Both are seen: two free bridges are ambiguous.
    assert!(axle::hook::openhands_session(&home.0, &keys, |_| true).is_none());

    let (ok, _) = a.close().await;
    assert!(ok);
    assert!(!file_of(pa).exists(), "its own file removed on exit");
    assert!(file_of(pb).exists(), "the other bridge's file stays");
    let (pid, _) =
        axle::hook::openhands_session(&home.0, &keys, axle::bridge::session_file::pid_alive)
            .expect("the remaining bridge pairs");
    assert_eq!(pid, pb);
    let _ = b.close().await;
}

/// A session in a subdirectory with a relative `GIT_DIR` (relative to the working directory)
/// and an explicit `GIT_WORK_TREE` still reads its own origin: the first lookup runs where
/// git found the repository, not at the top level, so the relative path keeps its meaning.
#[test]
fn a_relative_git_dir_from_a_subdirectory_still_reads_the_origin() {
    let root = TempDir::new();
    let repo = root.0.join("repo");
    repo_with_commit(&repo);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:ReyemTech/iac.git",
        ],
    );
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_axl"))
        .args(["project", "pin", "--show"])
        .current_dir(&sub)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &root.0)
        .env("GIT_DIR", "../.git")
        .env("GIT_WORK_TREE", &repo)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("github.com/reyemtech/iac"), "{text}");
}

/// Every request path a server that answers everything 404 has seen.
async fn recording_server(seen: Arc<Mutex<Vec<String>>>) -> String {
    use axum::http::{StatusCode, Uri};
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(uri.path().to_string());
            StatusCode::NOT_FOUND
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

fn sessions_dir_is_empty(home: &Path) -> bool {
    std::fs::read_dir(home.join(".axl").join("sessions"))
        .map(|mut d| d.next().is_none())
        .unwrap_or(true)
}

fn tool_names(tools: &[rmcp::model::Tool]) -> Vec<String> {
    let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn session_off_bridge_never_reaches_the_server() {
    let seen = Arc::default();
    let server = recording_server(Arc::clone(&seen)).await;
    let home = TempDir::new();
    let work = TempDir::new();
    let bridge = spawn_bridge_as(
        "claude-code",
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_TOKEN", "axl_test"),
            ("AXL_HEARTBEAT_MS", "50"),
            ("AXL_SESSION", "off"),
        ],
    )
    .await;

    let tools = bridge.client.list_all_tools().await.unwrap();
    assert_eq!(tool_names(&tools), tool_names(&AxleMcp::tool_definitions()));
    let (is_error, text) = bridge.call("whoami").await;
    assert!(is_error);
    assert!(text.starts_with("axle session off:"), "{text}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
    assert!(sessions_dir_is_empty(&home.0), "no session file");
    let (ok, stderr) = bridge.close().await;
    assert!(ok);
    assert!(stderr.contains("AXL_SESSION=off"), "{stderr}");
}

#[tokio::test]
async fn one_shot_codex_bridge_enrols_only_when_a_tool_is_called() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let server = recording_server(Arc::clone(&seen)).await;
    let home = TempDir::new();
    let work = TempDir::new();
    // Codex runs its MCP servers as children: the bridge's parent is `codex review`. Not
    // `exec`ed, so the shell running the fake stays the parent.
    let codex = common::fake_bin::fake_bin(
        &work.0.join("bin"),
        "codex",
        "#!/bin/sh\n\"$AXL_BIN\" bridge --harness codex\nstatus=$?\nexit $status\n",
    );
    let mut cmd = Command::new(&codex);
    cmd.args(["review", "--base", "main"])
        .current_dir(&work.0)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("AXL_BIN", env!("CARGO_BIN_EXE_axl"))
        .env("HOME", home.0.to_str().unwrap())
        .env("AXL_SERVER_URL", server.as_str())
        .env("AXL_TOKEN", "axl_test")
        .env("AXL_HEARTBEAT_MS", "50");
    let bridge = connect(cmd).await;

    // The listing goes to the server (a 404 here, then the version probe, so the built-in
    // catalog); it enrols nothing.
    let tools = bridge.client.list_all_tools().await.unwrap();
    assert_eq!(tool_names(&tools), tool_names(&AxleMcp::tool_definitions()));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|p| p == "/mcp" || p == "/healthz"),
        "only the listing before a tool call: {:?}",
        seen.lock().unwrap()
    );
    assert!(sessions_dir_is_empty(&home.0), "no session file");

    // The run calls a tool: from now on it is a session like any other.
    let _ = bridge.call("whoami").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let paths = seen.lock().unwrap().clone();
    assert!(paths.iter().any(|p| p == "/v1/register"), "{paths:?}");
    assert!(paths.iter().any(|p| p == "/mcp"), "{paths:?}");
    let (ok, stderr) = bridge.close().await;
    assert!(ok);
    assert!(stderr.contains("one-shot `codex review` run"), "{stderr}");
}

/// `ext_echo`: an embedder's tool for the listing test; never called.
struct Echo;

#[async_trait::async_trait]
impl axle::embed::ToolHandler for Echo {
    async fn call(
        &self,
        _: axle::embed::ToolContext,
        _: serde_json::Map<String, Value>,
    ) -> Result<axle::embed::ToolOutput, axle::embed::ToolError> {
        Ok(axle::embed::ToolOutput::text("echo"))
    }
}

#[tokio::test]
async fn one_shot_codex_bridge_lists_the_servers_extension_tools() {
    let (store, _file) = common::sqlite_store().await;
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let tools = axle::embed::ToolSet::new().with(axle::embed::ExtTool::new(
        "ext_echo",
        "an embedder's tool",
        serde_json::json!({"type": "object", "properties": {}}),
        Arc::new(Echo),
    ));
    let server = axle::embed::ServerBuilder::new(config, store.clone())
        .with_mcp_tools(tools)
        .build()
        .unwrap();
    let auth = axle::service::auth::AuthService::new(store.clone(), Arc::new(SystemClock));
    let (_, token) = auth.create("bridge").await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, server.router()).into_future());

    let home = TempDir::new();
    let work = TempDir::new();
    let codex = common::fake_bin::fake_bin(
        &work.0.join("bin"),
        "codex",
        "#!/bin/sh\n\"$AXL_BIN\" bridge --harness codex\nstatus=$?\nexit $status\n",
    );
    let mut cmd = Command::new(&codex);
    cmd.args(["exec", "hello"])
        .current_dir(&work.0)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("AXL_BIN", env!("CARGO_BIN_EXE_axl"))
        .env("HOME", home.0.to_str().unwrap())
        .env("AXL_SERVER_URL", url.as_str())
        .env("AXL_TOKEN", token.as_str())
        .env("AXL_HEARTBEAT_MS", "50");
    let bridge = connect(cmd).await;

    let names = tool_names(&bridge.client.list_all_tools().await.unwrap());
    assert!(names.iter().any(|n| n == "ext_echo"), "{names:?}");
    assert!(names.iter().any(|n| n == "whoami"), "{names:?}");
    // Listing is not a tool call: the run is still no session.
    assert!(store.list_sessions(None).await.unwrap().is_empty());
    assert!(sessions_dir_is_empty(&home.0), "no session file");
    let (ok, stderr) = bridge.close().await;
    assert!(ok);
    assert!(stderr.contains("one-shot `codex exec` run"), "{stderr}");
}

store_matrix!(bridge_forwards_the_skills_extension, |store: Arc<
    dyn Store,
>| async move {
    use rmcp::model::{ReadResourceRequestParams, SkillResources};
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    let token = state.auth.create("bridge").await.unwrap().1;
    let commit = "d".repeat(40);
    state
        .store
        .put_source(&axle::store::AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "acme/skills".into(),
            path: String::new(),
            reference: "main".into(),
            revision: commit.clone(),
            policy: "review".into(),
            mode: "serve".into(),
            applies_to: serde_json::json!("all"),
            audience: serde_json::json!([]),
            live_commit: None,
            seen_commit: Some(commit.clone()),
            origin: None,
            now: time::OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    state.skills.insert(
        "acme/skills",
        "",
        &commit,
        true,
        vec![axle::service::sources::Skill {
            name: "review".into(),
            description: "Review the diff.".into(),
            body: "Read every hunk.".into(),
            always: false,
            path: "skills/review/SKILL.md".into(),
            files: Default::default(),
        }],
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state)).into_future());
    let home = TempDir::new();
    let axl_dir = home.0.join(".axl");
    std::fs::create_dir_all(&axl_dir).unwrap();
    let token_file = axl_dir.join("token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    let work = TempDir::new();
    std::fs::write(
        work.0.join(".axl"),
        "project = \"github.com/reyemtech/bridge-skills\"\n",
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axl"));
    cmd.args(["bridge", "--harness", "claude-code"])
        .current_dir(&work.0)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("AXL_OPENCODE_BIN", "/nonexistent/opencode")
        .env("HOME", home.0.to_str().unwrap())
        .env("AXL_SERVER_URL", server.as_str())
        .env("AXL_HOST", "bridge-skills");
    let mut caps = ClientCapabilities::default();
    caps.extensions = Some(
        [(
            rmcp::model::SKILLS_EXTENSION_ID.to_string(),
            Default::default(),
        )]
        .into(),
    );
    let bridge = connect_caps(cmd, caps).await;
    let listed = bridge.client.list_skills(None).await.unwrap();
    assert_eq!(listed.skills.len(), 1);
    let SkillResources::Files(files) = &listed.skills[0].resources else {
        panic!("a manifest");
    };
    let read = bridge
        .client
        .read_resource(ReadResourceRequestParams::new(files[0].uri.clone()))
        .await
        .unwrap();
    let rmcp::model::ResourceContents::TextResourceContents { text, .. } = &read.contents[0] else {
        panic!("text contents");
    };
    files[0].verify(text.as_bytes()).unwrap();
    // The next SessionStart hook of this harness learns it from the marker.
    assert!(
        axle::bridge::session_file::skills_marker_path(&home.0, "claude-code")
            .unwrap()
            .exists()
    );

    // The bridge declares the extension upstream, so whoami leaves the skill out.
    let (is_error, text) = bridge.call("whoami").await;
    assert!(!is_error, "{text}");
    let me: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(me["skills"]["skills"], serde_json::json!([]), "{me}");
    bridge.close().await;
});
