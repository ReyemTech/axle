//! Web UI (spec §12, §7): login, CSRF, overview, board and the live stream, against
//! in-memory SQLite with oneshot requests and HTML assertions.
//!
//! One binary, one module per area (`board`, `tasks`, `plan_gate`, …). This file holds the
//! test app and the helpers more than one area uses; each module starts with `use super::*`.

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

mod activity;
mod admin_health;
mod auth;
mod auto_merge;
mod autonomy;
mod backlog;
mod blocked;
mod board;
mod brand;
mod chat;
mod components;
mod compression;
mod config_repo;
mod contrast;
mod declutter;
mod delegations;
mod delivery_panel;
mod delivery_signals;
mod effects;
mod engine;
mod fleet;
mod github_source;
mod handoff;
mod home;
mod knowledge;
mod links;
mod lint;
mod live;
mod machines;
mod markdown;
mod nav;
mod needs;
mod options;
mod picker;
mod plan_gate;
mod process_metrics;
mod project_delivery;
mod projects;
mod projects_app;
mod queue;
mod requests;
mod reservations;
mod session;
mod settings;
mod stage_board;
mod stalls;
mod tasks;
mod tokens;
mod transport;
mod wake;

// The `tests/ui_*.rs` files, one module each.
#[path = "../ui_connect.rs"]
mod ui_connect;
#[path = "../ui_settings.rs"]
mod ui_settings;
#[path = "../ui_usage.rs"]
mod ui_usage;

#[path = "../common/pausing_store.rs"]
mod pausing_store;

#[path = "../common/app_key.rs"]
#[allow(dead_code)]
mod app_key;

#[path = "../common/github_stub.rs"]
#[allow(dead_code)]
mod github_stub;

const SECRET: &str = "test-secret-0123456789";
const INFRA: &str = "github.com/acme/platform-infra";

struct App {
    pool: sqlx::SqlitePool,
    state: AppState,
    clock: Arc<TestClock>,
    router: Router,
}

async fn app_with(configure: impl FnOnce(&mut ServerConfig)) -> App {
    app_on(configure, |s| s).await
}

/// `app()` on a `PausingStore`, so a test can hold one store call of a request.
async fn app_pausing() -> (App, Arc<pausing_store::PausingStore>) {
    let mut held = None;
    let app = app_on(
        |_| {},
        |s| {
            let p = pausing_store::PausingStore::new(s);
            held = Some(p.clone());
            p
        },
    )
    .await;
    (app, held.expect("wrapped"))
}

async fn app_on(
    configure: impl FnOnce(&mut ServerConfig),
    wrap: impl FnOnce(Arc<dyn axle::store::Store>) -> Arc<dyn axle::store::Store>,
) -> App {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store = wrap(Arc::new(
        SqliteStore::from_pool(pool.clone()).await.unwrap(),
    ));
    let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
    let mut config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap();
    configure(&mut config);
    let state = AppState::new(store, clock.clone(), config).with_timing(axle::http::Timing {
        pulse_min_gap: PULSE_GAP,
        // Cold unless a test opts in: most write between full pages without an event.
        pulse_warm_for: Duration::ZERO,
        ..Default::default()
    });
    App {
        pool,
        router: router(state.clone()),
        state,
        clock,
    }
}

/// The pulse hub's gap between computations in these tests (production: 1 s).
const PULSE_GAP: Duration = Duration::from_millis(200);

/// Waits out the pulse gap, so the next event is computed at once.
async fn past_the_pulse_gap() {
    tokio::time::sleep(PULSE_GAP + Duration::from_millis(100)).await;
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

    /// The `name` attribute of every element matching `css`.
    fn attrs(&self, css: &str, name: &str) -> Vec<String> {
        let sel = Selector::parse(css).unwrap();
        self.html()
            .select(&sel)
            .filter_map(|e| e.value().attr(name).map(str::to_string))
            .collect()
    }

    /// The tip (`ui::tipped`) of each element matching `css`: the text of the element its
    /// `aria-describedby` names. Panics when a matching element has no tip on the page.
    fn tips(&self, css: &str) -> Vec<String> {
        let html = self.html();
        let sel = Selector::parse(css).unwrap();
        html.select(&sel)
            .map(|e| {
                let id = e
                    .value()
                    .attr("aria-describedby")
                    .unwrap_or_else(|| panic!("{css} has no aria-describedby"));
                let tip = Selector::parse(&format!("[id='{id}']")).unwrap();
                let tip = html
                    .select(&tip)
                    .next()
                    .unwrap_or_else(|| panic!("no tip #{id} for {css}"));
                tip.text().collect::<String>()
            })
            .collect()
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

/// A follow-up subtask of `parent` fixing `kind` (`review`, `ci`, `conflict`, `restack`) on
/// PR `number`, as `service::delivery::followup` makes one: by Axle, its body ending in the
/// round tag. Under a running `parent` with work of its own it goes beside it, under the
/// parent put above it.
async fn followup(app: &App, parent: &Task, kind: &str, number: i64) -> Task {
    app.state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: parent.project_id,
                parent_id: Some(parent.id),
                title: format!("Fix {kind} on PR #{number}"),
                body: format!(
                    "PR #{number} needs a fix. Its task {} is held by another session.\n\n\
                     Axle follow-up round: github.com/acme/web-app#{number} pr_followup:{kind} \
                     round:1",
                    axle::domain::short_id(parent.id)
                ),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap()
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
        .map(|e| shown_text(e, "").trim().to_string())
        .collect()
}

/// `e`'s text nodes joined by `sep`, as the page shows them: without its tips
/// (`ui::tipped`), which show only on hover or focus; `Page::tips` reads those.
fn shown_text(e: scraper::ElementRef, sep: &str) -> String {
    e.descendants()
        .filter_map(|n| n.value().as_text().map(|t| (n, t)))
        .filter(|(n, _)| {
            !n.ancestors().any(|a| {
                a.value()
                    .as_element()
                    .is_some_and(|el| el.has_class("tip", scraper::CaseSensitivity::CaseSensitive))
            })
        })
        .map(|(_, t)| &**t)
        .collect::<Vec<_>>()
        .join(sep)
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

// ---------------------------------------------------------------- helpers several areas use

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

/// A standing job named `name` in `by`'s project, pinning `by` (its host and harness).
async fn standing_job(app: &App, by: &Resolved, name: &str) -> axle::store::StandingJob {
    let written = app
        .state
        .store
        .create_standing_job(&axle::store::StandingJobDraft {
            id: axle::domain::StandingJobId::new(),
            project: by.agent.project_id.unwrap(),
            name,
            instructions: "Triage each new issue.",
            pin_host: Some(&by.agent.host),
            pin_harness: Some(&by.agent.harness),
            sources: None,
            close_issue_on_cancel: false,
            now: axle::clock::Clock::now(&*app.clock),
        })
        .await
        .unwrap();
    match written {
        axle::store::StandingJobWrite::Saved(job) => job,
        other => panic!("not saved: {other:?}"),
    }
}

/// Marks `task` as having come through `job` (what an import through the job writes).
async fn through_job(app: &App, task: TaskId, job: &axle::store::StandingJob) {
    sqlx::query("UPDATE tasks SET standing_job_id = ?1 WHERE id = ?2")
        .bind(job.id.to_string())
        .bind(task.to_string())
        .execute(&app.pool)
        .await
        .unwrap();
}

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
                requires_plan: Some(true),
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
            None,
        )
        .await
        .unwrap();
    task
}

/// Resubmits `task`'s plan with two acceptance specs, one carrying markup to escape.
async fn propose_with_specs(app: &App, by: &Resolved, task: TaskId) {
    let spec = |name: &str, then: &str| axle::service::specs::Spec {
        name: name.into(),
        given: "a bucket".into(),
        when: "the app reads it".into(),
        then: then.into(),
        run: "cargo test bucket".into(),
    };
    app.state
        .tasks
        .propose_plan_on(
            by,
            task,
            "1. add the bucket".into(),
            None,
            None,
            vec![
                spec("reads-bucket", "it gets the file"),
                spec("no-script", "<script>alert(1)</script> shows as text"),
            ],
        )
        .await
        .unwrap();
}

/// The plan specs table rows under `scope` on `page`: each row's cells joined by ` | `.
fn spec_rows(page: &Page, scope: &str) -> Vec<String> {
    let sel = Selector::parse(&format!("{scope} .plan-specs .spec-table tbody tr")).unwrap();
    page.html()
        .select(&sel)
        .map(|r| shown_text(r, " | ").trim().to_string())
        .collect()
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
    let board = with_rows(app, "/ui/board", cookie).await;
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

/// Blocks `id` (claimed by `by`) with a reason, what it waits on and what unblocks it.
async fn block(app: &App, by: &Resolved, id: TaskId, reason: &str, on: WaitingOn, unblock: &str) {
    app.state
        .tasks
        .block_with(
            by,
            id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some(reason.into()),
                waiting_on: Some(on),
                unblock: Some(unblock.into()),
                until: None,
            },
        )
        .await
        .unwrap();
}

/// `path` (the board or the overview) as a browser shows it once the Needs you strip is
/// opened: its rows, which load on open, spliced into the page.
async fn with_rows(app: &App, path: &str, cookie: &str) -> Page {
    let mut page = app.get(path, Some(cookie)).await;
    let Some(start) = page.body.find("<ul class=\"need-rows\" hx-get") else {
        return page;
    };
    let end = start + page.body[start..].find("</ul>").unwrap() + "</ul>".len();
    let rows = app
        .send(
            Request::get("/ui/needs-you/rows")
                .header(header::COOKIE, cookie)
                .header("HX-Request", "true")
                .header("HX-Current-URL", format!("http://localhost{path}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(rows.status, StatusCode::OK);
    page.body.replace_range(start..end, &rows.body);
    page
}

/// An htmx request (not boosted) from the page at `current` (a path), as an item action
/// (`body`: a form) or the counters sink (`GET /ui/counters`) sends it.
async fn hx_from(
    app: &App,
    method: &str,
    path: &str,
    cookie: &str,
    current: &str,
    body: Option<String>,
) -> Page {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header("HX-Request", "true")
        .header("HX-Current-URL", format!("http://localhost{current}"));
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(b)
        }
        None => Body::empty(),
    };
    app.send(req.body(body).unwrap()).await
}

/// The live counters (`GET /ui/counters`) as the page at `current` asks for them.
async fn counters_from(app: &App, cookie: &str, current: &str) -> Page {
    let page = hx_from(app, "GET", "/ui/counters", cookie, current, None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page
}

/// The text of the out-of-band element `#id` in an htmx answer, if it carries one.
fn oob(page: &Page, id: &str) -> Option<String> {
    let sel = Selector::parse(&format!("#{id}[hx-swap-oob]")).unwrap();
    page.html()
        .select(&sel)
        .next()
        .map(|e| e.text().collect::<String>().trim().to_string())
}

/// The "need you" count of a pushed `pulse` frame.
fn need_of(pulse: &str) -> Option<String> {
    let f = Html::parse_fragment(pulse);
    let sel = Selector::parse("a.pulse-item[href=\"/ui/needs\"] .num").unwrap();
    f.select(&sel).next().map(|e| e.text().collect::<String>())
}

/// The first `pulse` push whose "need you" count is `n`.
async fn pulse_needing(
    stream: &mut (impl futures_util::Stream<Item = String> + Unpin),
    n: &str,
) -> String {
    loop {
        let p = wait_for_event(stream, "pulse", Duration::from_secs(4))
            .await
            .unwrap_or_else(|| panic!("no pulse with {n} need you"));
        if need_of(&p).as_deref() == Some(n) {
            return p;
        }
    }
}
