//! Web UI (spec §12, §7): login, CSRF, overview, board and the live stream, against
//! in-memory SQLite with oneshot requests and HTML assertions.

use std::sync::Arc;
use std::time::Duration;

use axle::clock::TestClock;
use axle::config::{ServerConfig, UiAuth};
use axle::domain::{Actor, Address, Importance, SessionId, Task, TaskId, TaskStatus, WaitingOn};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::NewMessage;
use axle::service::tasks::{BlockInput, Caller, ClaimOutcome, Completion, NewTask};
use axle::store::sqlite::SqliteStore;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use scraper::{Html, Selector};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use time::macros::datetime;
use tower::ServiceExt;

mod auth;
mod blocked;
mod board;
mod declutter;
mod delivery_panel;
mod history;
mod links;
mod live;
mod markdown;
mod plan_gate;
mod project_delivery;
mod requests;
mod session;
mod stage_board;
mod tasks;
mod wake;

const SECRET: &str = "test-secret-0123456789";
const INFRA: &str = "github.com/acme/platform-infra";

struct App {
    pool: sqlx::SqlitePool,
    state: AppState,
    clock: Arc<TestClock>,
    router: Router,
}

async fn app_with(configure: impl FnOnce(&mut ServerConfig)) -> App {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store = Arc::new(SqliteStore::from_pool(pool.clone()).await.unwrap());
    let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
    let mut config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap();
    configure(&mut config);
    let state = AppState::new(store, clock.clone(), config);
    App {
        pool,
        router: router(state.clone()),
        state,
        clock,
    }
}

async fn app() -> App {
    app_with(|_| {}).await
}

struct Page {
    status: StatusCode,
    location: Option<String>,
    set_cookie: Option<String>,
    body: String,
}

impl Page {
    fn html(&self) -> Html {
        Html::parse_document(&self.body)
    }

    /// Every text node, joined by spaces.
    fn text(&self) -> String {
        self.html()
            .root_element()
            .text()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl App {
    async fn send(&self, req: Request<Body>) -> Page {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let header = |name| {
            res.headers()
                .get(name)
                .map(|v: &header::HeaderValue| v.to_str().unwrap().to_string())
        };
        let location = header(header::LOCATION);
        let set_cookie = header(header::SET_COOKIE);
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Page {
            status,
            location,
            set_cookie,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    async fn get(&self, path: &str, cookie: Option<&str>) -> Page {
        let mut req = Request::get(path);
        if let Some(c) = cookie {
            req = req.header(header::COOKIE, c);
        }
        self.send(req.body(Body::empty()).unwrap()).await
    }

    async fn post_form(&self, path: &str, cookie: Option<&str>, form: &str) -> Page {
        let mut req =
            Request::post(path).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(c) = cookie {
            req = req.header(header::COOKIE, c);
        }
        self.send(req.body(Body::from(form.to_string())).unwrap())
            .await
    }

    /// Logs in with the admin secret; returns the `name=value` cookie pair.
    async fn login(&self) -> String {
        let page = self
            .post_form("/ui/login", None, &format!("secret={SECRET}"))
            .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        assert_eq!(page.location.as_deref(), Some("/ui"));
        cookie_pair(page.set_cookie.as_deref().expect("session cookie"))
    }

    /// An agent session in `project` that heartbeats at the current clock.
    async fn agent(&self, project: &str, host: &str, harness: &str) -> Resolved {
        self.agent_in(project, None, host, harness).await
    }

    /// `agent`, from a folder with the bridge's folder hash `folder`.
    async fn agent_in(
        &self,
        project: &str,
        folder: Option<&str>,
        host: &str,
        harness: &str,
    ) -> Resolved {
        let (token, _) = self.state.auth.create("test").await.unwrap();
        IdentityService::resolve(
            &*self.state.store,
            &*self.state.clock,
            IdentityInput {
                project_key: Some(project.into()),
                folder: folder.map(str::to_string),
                host: host.into(),
                harness: harness.into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    async fn task(&self, by: &Resolved, title: &str, parent: Option<TaskId>) -> Task {
        self.state
            .tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    parent_id: parent,
                    title: title.into(),
                    body: "body".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn claim(&self, by: &Resolved, id: TaskId) {
        let outcome = self.state.tasks.claim(by, id).await.unwrap();
        assert!(matches!(outcome, ClaimOutcome::Claimed(_)), "{outcome:?}");
    }

    async fn complete(&self, by: &Resolved, id: TaskId) {
        self.claim(by, id).await;
        self.state
            .tasks
            .complete(
                by,
                id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
    }
}

/// `axl_ui_<suffix>=abc` from a `Set-Cookie` value.
fn cookie_pair(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().trim().to_string()
}

fn csrf_of(page: &Page) -> String {
    let sel = Selector::parse("meta[name=csrf-token]").unwrap();
    page.html()
        .select(&sel)
        .next()
        .expect("csrf meta tag")
        .value()
        .attr("content")
        .unwrap()
        .to_string()
}

fn select_texts(page: &Page, css: &str) -> Vec<String> {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .map(|e| e.text().collect::<String>().trim().to_string())
        .collect()
}

/// An app whose UI has no sign-in (`AXL_UI_AUTH=none`), resolved from the environment.
async fn open_app(vars: &'static [(&'static str, &'static str)]) -> App {
    app_with(|c| {
        *c = ServerConfig::from_lookup(|k| {
            if k == "DATABASE_URL" {
                return Some("sqlite::memory:".into());
            }
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        })
        .unwrap();
        assert_eq!(c.ui_auth, UiAuth::None);
    })
    .await
}

fn get_host(path: &str, host: &str, cookie: Option<&str>) -> Request<Body> {
    let mut req = Request::get(path).header(header::HOST, host);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    req.body(Body::empty()).unwrap()
}

async fn board_with_done(app: &App, titles: &[&str]) -> (Vec<Task>, String, String) {
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let mut tasks = Vec::new();
    for t in titles {
        let task = app.task(&infra, t, None).await;
        app.complete(&infra, task.id).await;
        tasks.push(task);
    }
    let cookie = app.login().await;
    let csrf = csrf_for(app, &cookie).await;
    (tasks, cookie, csrf)
}

/// Reads the stream until an event named `name` with data arrives within `wait`; returns
/// its data.
async fn wait_for_event(
    stream: &mut (impl futures_util::Stream<Item = String> + Unpin),
    name: &str,
    wait: Duration,
) -> Option<String> {
    let mut buf = String::new();
    tokio::time::timeout(wait, async {
        while let Some(chunk) = stream.next().await {
            buf.push_str(&chunk);
            while let Some(end) = buf.find("\n\n") {
                let frame: String = buf.drain(..end + 2).collect();
                let mut event = None;
                let mut data = Vec::new();
                for line in frame.lines() {
                    if let Some(n) = line.strip_prefix("event: ") {
                        event = Some(n.to_string());
                    } else if let Some(d) = line.strip_prefix("data: ") {
                        data.push(d.to_string());
                    } else if line == "data:" {
                        data.push(String::new());
                    }
                }
                // Like a browser, ignore events without data.
                if event.as_deref() == Some(name) && !data.is_empty() {
                    return Some(data.join("\n"));
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// Opens `/ui/live` with `cookie`; returns the body as text chunks.
async fn open_live(app: &App, cookie: &str) -> impl futures_util::Stream<Item = String> + Unpin {
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/ui/live")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    res.into_body()
        .into_data_stream()
        .map(|c| String::from_utf8(c.unwrap().to_vec()).unwrap())
}

// ---------------------------------------------------------------- task 10: task page, inbox, actions

/// The session's CSRF token, read from the overview.
async fn csrf_for(app: &App, cookie: &str) -> String {
    csrf_of(&app.get("/ui/", Some(cookie)).await)
}

/// A form body with `csrf` first, values url-encoded.
fn form(csrf: &str, fields: &[(&str, &str)]) -> String {
    let mut all = vec![("csrf", csrf)];
    all.extend_from_slice(fields);
    serde_urlencoded::to_string(&all).unwrap()
}

// ---------------------------------------------------------------- plan gate and needs-you

const WEB_APP: &str = "github.com/acme/web-app";

/// A human-created gated task in `by`'s project, claimed by `by` and with a plan submitted.
async fn submitted_plan(app: &App, by: &Resolved, title: &str) -> Task {
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: by.agent.project_id.unwrap(),
                title: title.into(),
                body: "split the work".into(),
                requires_plan: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(by, task.id).await;
    app.state
        .tasks
        .propose_plan(
            by,
            task.id,
            "1. platform-infra: add the bucket\n2. web-app: read it".into(),
        )
        .await
        .unwrap();
    task
}

fn input_value(page: &Page, css: &str) -> String {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .next()
        .unwrap_or_else(|| panic!("no {css}"))
        .value()
        .attr("value")
        .unwrap()
        .to_string()
}

/// An urgent message from `from` to the human.
async fn urgent_to_human(app: &App, from: &Resolved, subject: &str) -> axle::domain::Message {
    app.state
        .messages
        .send(
            &Actor::Agent(from.agent.id, from.session.id),
            NewMessage {
                to: Address::Human,
                subject: Some(subject.into()),
                body: "please look".into(),
                importance: Importance::Urgent,
                reply_to: None,
            },
        )
        .await
        .unwrap()
}

async fn need_titles(app: &App, cookie: &str) -> (Vec<String>, String) {
    let board = app.get("/ui/board", Some(cookie)).await;
    (
        select_texts(&board, "#needs-you .card-title"),
        select_texts(&board, "#pulse .pulse-item")[2].clone(),
    )
}

fn href_of(page: &Page, css: &str) -> String {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .next()
        .unwrap_or_else(|| panic!("no element matches {css}"))
        .value()
        .attr("href")
        .unwrap()
        .to_string()
}

/// An urgent question from `from` to the human offering `options`.
async fn question(
    app: &App,
    from: &Resolved,
    subject: &str,
    options: &[&str],
) -> axle::domain::Message {
    let options: Vec<String> = options.iter().map(|o| o.to_string()).collect();
    app.state
        .messages
        .send_with_options(
            &Actor::Agent(from.agent.id, from.session.id),
            NewMessage {
                to: Address::Human,
                subject: Some(subject.into()),
                body: "which way?".into(),
                importance: Importance::Urgent,
                reply_to: None,
            },
            &options,
        )
        .await
        .unwrap()
}

// ---------------------------------------------------------------- blocked tasks explained

/// Blocks `id` (claimed by `by`) with a reason, what it waits on and what unblocks it.
async fn block(app: &App, by: &Resolved, id: TaskId, reason: &str, on: WaitingOn, unblock: &str) {
    app.state
        .tasks
        .block_with(
            by,
            id,
            BlockInput {
                reason: Some(reason.into()),
                waiting_on: Some(on),
                unblock: Some(unblock.into()),
            },
        )
        .await
        .unwrap();
}

// ---------------------------------------------------------------- the GitHub delivery source

mod github_source {
    use super::*;
    use axle::clock::Clock;
    use axle::delivery::github::credentials::SecretToken;
    use axle::domain::DeliveryStage::{InPr, Merged};
    use axle::domain::{CiState, HealthState, PrState};
    use axle::store::{CiWrite, PrSnapshot};

    const WEB: &str = "github.com/acme/web";
    const PR: &str = "https://github.com/acme/web/pull/12";

    async fn with_token() -> App {
        app_with(|c| c.github.token = Some(SecretToken::new("ghp_SECRET123".into()))).await
    }

    /// An agent in WEB with stages on and a claimed task linked to PR #12.
    async fn linked(app: &App) -> (Resolved, Task) {
        let agent = app.agent(WEB, "mac", "claude-code").await;
        let project = app
            .state
            .store
            .get_project(agent.agent.project_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        app.state
            .delivery
            .set_stages(&project, vec![InPr, Merged])
            .await
            .unwrap();
        let task = app.task(&agent, "ship it", None).await;
        app.claim(&agent, task.id).await;
        app.state
            .delivery
            .link_pr(Caller::Agent(&agent), task.id, PR)
            .await
            .unwrap();
        (agent, task)
    }

    async fn read_by_github(app: &App, task: &Task, title: &str, ci: CiState) {
        let store = &app.state.store;
        store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web".into(),
                    number: 12,
                    state: PrState::Open,
                    title: title.into(),
                    head_ref: "feat/x".into(),
                    head_sha: "aa1".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: Some("clean".into()),
                },
                app.clock.now(),
            )
            .await
            .unwrap();
        store
            .set_ci(&CiWrite {
                task: task.id,
                head_sha: "aa1".into(),
                state: ci,
                failing: vec![],
                note: None,
                now: app.clock.now(),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn banner_states() {
        // No stages anywhere: nothing to say.
        let app = with_token().await;
        let cookie = app.login().await;
        let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.text().trim().is_empty(), "{}", page.body);

        linked(&app).await;
        let store = &app.state.store;
        let at = datetime!(2026-11-27 10:02 UTC);
        store
            .set_github_health("token", HealthState::Rejected, None, at)
            .await
            .unwrap();
        let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
        assert!(
            page.text()
                .contains("GitHub token rejected since 10:02 — delivery stages are paused."),
            "{}",
            page.body
        );
        assert!(!page.body.contains("SECRET"));
        store
            .set_github_health(
                "token",
                HealthState::RateLimited,
                Some(datetime!(2026-11-27 10:40 UTC)),
                at,
            )
            .await
            .unwrap();
        let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
        assert!(page.text().contains("GitHub rate limited until 10:40"));
        store
            .set_github_health("token", HealthState::Ok, None, at)
            .await
            .unwrap();
        let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
        assert!(page.text().trim().is_empty(), "the banner clears");

        // No token at all, with a project that uses GitHub.
        let bare = app_with(|_| {}).await;
        let cookie = bare.login().await;
        linked(&bare).await;
        let page = bare.get("/ui/delivery/banner", Some(&cookie)).await;
        assert!(
            page.text()
                .contains("GitHub token missing — delivery stages are paused.")
        );
    }

    #[tokio::test]
    async fn task_page_review_status_and_chips() {
        let app = with_token().await;
        let cookie = app.login().await;
        let (_, task) = linked(&app).await;
        // Before GitHub has read the PR, no CI word is guessed.
        let path = format!("/ui/tasks/{}", task.id);
        let page = app.get(&path, Some(&cookie)).await;
        assert!(!page.text().contains("Open PR to merge"));
        read_by_github(&app, &task, "<script>alert(1)</script>", CiState::Passing).await;
        let page = app.get(&path, Some(&cookie)).await;
        assert!(page.text().contains("Open PR to merge"), "{}", page.body);
        assert!(
            page.text()
                .contains("CI passing · mergeable · no reviews yet"),
            "{}",
            page.body
        );
        assert!(page.body.contains("Recheck now"));
        let board = app.get("/ui/board", Some(&cookie)).await;
        let sel = Selector::parse("a.chip[data-chip=ci-ok]").unwrap();
        let html = board.html();
        let chip = html.select(&sel).next().expect("CI chip on the card");
        assert_eq!(chip.text().collect::<String>(), "CI passing");
        assert_eq!(
            chip.value().attr("href"),
            Some("https://github.com/acme/web/pull/12/checks")
        );
        assert!(!board.body.contains("<script>alert"));
    }

    #[tokio::test]
    async fn stalled_chip_on_rejected_token() {
        let app = with_token().await;
        let cookie = app.login().await;
        let (_, task) = linked(&app).await;
        read_by_github(&app, &task, "change", CiState::Failing).await;
        app.state
            .store
            .set_github_health("token", HealthState::Rejected, None, app.clock.now())
            .await
            .unwrap();
        let board = app.get("/ui/board", Some(&cookie)).await;
        assert!(
            board.text().contains("stalled · GitHub token rejected"),
            "{}",
            board.body
        );
        assert!(board.text().contains("CI failing"));
    }

    #[tokio::test]
    async fn recheck_requires_csrf_and_nudges() {
        let app = with_token().await;
        let cookie = app.login().await;
        let (_, task) = linked(&app).await;
        let path = format!("/ui/tasks/{}/recheck", task.id);
        let refused = app.post_form(&path, Some(&cookie), "").await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        let csrf = csrf_for(&app, &cookie).await;
        let r = app
            .post_form(&path, Some(&cookie), &format!("csrf={csrf}"))
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let back = format!("/ui/tasks/{}?rechecked=1", task.id);
        assert_eq!(r.location.as_deref(), Some(back.as_str()));
        let page = app.get(&back, Some(&cookie)).await;
        assert!(page.text().contains("Recheck requested"));

        // Without a token there is nothing to nudge.
        let bare = app_with(|_| {}).await;
        let cookie = bare.login().await;
        let (_, task) = linked(&bare).await;
        let csrf = csrf_for(&bare, &cookie).await;
        let r = bare
            .post_form(
                &format!("/ui/tasks/{}/recheck", task.id),
                Some(&cookie),
                &format!("csrf={csrf}"),
            )
            .await;
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert!(r.text().contains("AXL_GITHUB_TOKEN"));
    }
}
