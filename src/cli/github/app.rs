//! `axl github app create [--org ORG]`: register a GitHub App from a manifest (spec §7).
//!
//! 1. A loopback callback server starts on `127.0.0.1`.
//! 2. The browser opens its page, which posts the manifest (Axle's permissions, events and
//!    webhook URL) to GitHub's new-App form; the owner clicks **Create**.
//! 3. GitHub redirects back with a code and the `state` the page sent; any other `state` is
//!    refused and the CLI keeps waiting.
//! 4. The code is exchanged (`POST /app-manifests/{code}/conversions`, no credential) for
//!    the App's ID, private key and webhook secret.
//! 5. They are sent to the server (`POST /v1/admin/github/app`, stored sealed), or printed
//!    with `--print` for the operator's own secret store.
//! 6. The App's **Install** page opens.

use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{GithubEnv, OwnerClient, decode, notes, usage};
use crate::cli::flow::Level;
use crate::client::ClientError;
use crate::delivery::github::permissions::{APP_EVENTS, APP_PERMISSIONS, WORKFLOWS};
use crate::service::forge_status::{GithubInfo, WEBHOOK_PATH};

/// The server's install callback (DE 5/8), under its public URL.
pub const INSTALL_CALLBACK_PATH: &str = "/v1/forge/github/install/callback";

/// How long the manifest code exchange may take.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct AppCreateArgs {
    /// Create the App under this organization instead of the signed-in user.
    pub org: Option<String>,
    /// The App's name (GitHub names are unique; the form lets you change it too).
    pub name: Option<String>,
    /// Where GitHub delivers webhooks, instead of the server's own URL.
    pub webhook_url: Option<String>,
    /// Ask for Workflows: write too.
    pub workflows: bool,
    /// Print the App's secrets as env lines instead of storing them on the server.
    pub print: bool,
    pub no_browser: bool,
    /// Create another App even though the server already has one (otherwise `create` hands
    /// off to `sync`).
    pub new_app: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppCreateOutcome {
    pub app_id: String,
    pub slug: String,
    pub stored: bool,
    pub install_url: String,
    /// Set when the server already had an App and `create` checked it with `sync` instead.
    pub synced: Option<super::AppSyncOutcome>,
}

/// The App manifest GitHub's new-App form takes.
pub fn manifest(
    name: &str,
    home_url: &str,
    webhook_url: &str,
    webhook_active: bool,
    redirect_url: &str,
    workflows: bool,
) -> Value {
    let mut perms = serde_json::Map::new();
    for (name, level) in APP_PERMISSIONS {
        perms.insert((*name).to_string(), json!(level));
    }
    if workflows {
        perms.insert(WORKFLOWS.0.to_string(), json!(WORKFLOWS.1));
    }
    json!({
        "name": name,
        "url": home_url,
        "hook_attributes": { "url": webhook_url, "active": webhook_active },
        "redirect_url": redirect_url,
        // The install callback proves who installed through OAuth (DE 5/8), so GitHub sends
        // the installer back to it with a code, on install and on every change.
        "request_oauth_on_install": true,
        "setup_url": format!("{}{INSTALL_CALLBACK_PATH}", home_url.trim_end_matches('/')),
        "setup_on_update": true,
        "callback_urls": [format!("{}{INSTALL_CALLBACK_PATH}", home_url.trim_end_matches('/'))],
        "public": false,
        "default_permissions": perms,
        "default_events": APP_EVENTS,
    })
}

/// GitHub's new-App form: under the user, or under `org`.
pub fn new_app_url(web_url: &str, org: Option<&str>, state: &str) -> String {
    let web = web_url.trim_end_matches('/');
    match org.map(str::trim).filter(|o| !o.is_empty()) {
        Some(org) => format!("{web}/organizations/{org}/settings/apps/new?state={state}"),
        None => format!("{web}/settings/apps/new?state={state}"),
    }
}

/// Whether `url` names this machine, which GitHub cannot deliver webhooks to.
fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h == "localhost" || h.starts_with("127.") || h == "[::1]" || h == "::1")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn random_state() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct CallbackState {
    state: String,
    page: String,
    tx: Mutex<Option<oneshot::Sender<String>>>,
}

#[derive(Deserialize)]
struct Redirect {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

const DONE_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Axle</title>\
    <p>GitHub created the App. Return to your terminal; axl continues there.</p>";

async fn serve_page(State(cb): State<Arc<CallbackState>>) -> Html<String> {
    Html(cb.page.clone())
}

async fn redirected(State(cb): State<Arc<CallbackState>>, Query(q): Query<Redirect>) -> Response {
    if q.state != cb.state || q.code.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html(
                "<!doctype html><meta charset=utf-8><title>Axle</title>\
                 <p>This redirect does not match the App axl asked for; it was ignored.</p>"
                    .to_string(),
            ),
        )
            .into_response();
    }
    if let Some(tx) = cb.tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
        let _ = tx.send(q.code.trim().to_string());
    }
    Html(DONE_PAGE.to_string()).into_response()
}

/// The loopback server GitHub redirects to after **Create**.
pub struct Callback {
    url: String,
    state: String,
    rx: oneshot::Receiver<String>,
    server: tokio::task::JoinHandle<()>,
}

impl Callback {
    /// Starts on a free `127.0.0.1` port. `form` builds the page from the redirect URL and
    /// the `state`: the form that posts the manifest to GitHub.
    pub async fn start(form: impl FnOnce(&str, &str) -> String) -> Result<Callback, ClientError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let state = random_state();
        let page = form(&format!("{url}/callback"), &state);
        let (tx, rx) = oneshot::channel();
        let shared = Arc::new(CallbackState {
            state: state.clone(),
            page,
            tx: Mutex::new(Some(tx)),
        });
        let app = axum::Router::new()
            .route("/", get(serve_page))
            .route("/callback", get(redirected))
            .with_state(shared);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Callback {
            url,
            state,
            rx,
            server,
        })
    }

    /// The page to open in the browser.
    pub fn url(&self) -> String {
        format!("{}/", self.url)
    }

    /// The `state` GitHub must send back.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Waits for GitHub's redirect, at most `wait`.
    pub async fn code(self, wait: Duration) -> Result<String, ClientError> {
        let got = tokio::time::timeout(wait, self.rx).await;
        // Give the browser its answer page before the server stops.
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.server.abort();
        match got {
            Ok(Ok(code)) => Ok(code),
            _ => Err(usage(
                "GitHub did not redirect back in time; run axl github app create again",
            )),
        }
    }
}

/// The page the browser opens: a form that posts `manifest` to `action`, submitted at once
/// (a button for a browser without scripts).
fn form_page(action: &str, manifest: &Value) -> String {
    format!(
        "<!doctype html><meta charset=utf-8><title>Axle: create the GitHub App</title>\
         <form method=post action=\"{}\">\
         <input type=hidden name=manifest value=\"{}\">\
         <p>Sending Axle's App manifest to GitHub…</p>\
         <button type=submit>Continue to GitHub</button></form>\
         <script>document.forms[0].submit()</script>",
        escape(action),
        escape(&manifest.to_string())
    )
}

#[derive(Deserialize)]
struct Conversion {
    id: i64,
    slug: String,
    pem: String,
    #[serde(default)]
    webhook_secret: Option<String>,
    html_url: String,
    /// The App's OAuth client, which the install callback uses to prove who installed.
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
}

async fn exchange(api_url: &str, code: &str) -> Result<Conversion, ClientError> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(EXCHANGE_TIMEOUT)
        .build()
        .map_err(|e| ClientError::Http(e.to_string()))?;
    let code: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let res = http
        .post(format!(
            "{}/app-manifests/{code}/conversions",
            api_url.trim_end_matches('/')
        ))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header(reqwest::header::USER_AGENT, "axle")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|_| {
            ClientError::Http("cannot reach GitHub to exchange the manifest code".into())
        })?;
    let status = res.status();
    if !status.is_success() {
        return Err(ClientError::Server(format!(
            "GitHub refused the manifest code (HTTP {}). If GitHub created the App anyway, \
             delete it under Settings > Developer settings > GitHub Apps, then run axl github \
             app create again",
            status.as_u16()
        )));
    }
    res.json().await.map_err(|_| {
        ClientError::Server("GitHub's answer for the manifest code is unreadable".into())
    })
}

/// The App's secrets as env lines, as `--print` writes them.
fn env_lines(app_id: &str, app: &Conversion) -> String {
    let mut out = format!(
        "AXL_GITHUB_APP_ID={app_id}\nAXL_GITHUB_APP_PRIVATE_KEY={}\n",
        quoted(app.pem.trim())
    );
    if let Some(s) = &app.webhook_secret {
        out.push_str(&format!("AXL_GITHUB_WEBHOOK_SECRET={s}\n"));
    }
    if let Some(id) = &app.client_id {
        out.push_str(&format!("AXL_GITHUB_APP_CLIENT_ID={id}\n"));
    }
    if let Some(secret) = &app.client_secret {
        out.push_str(&format!("AXL_GITHUB_APP_CLIENT_SECRET={secret}\n"));
    }
    out
}

/// Writes `lines` to `~/.axl/github-app-<id>.env`, owner-only (0600) and never over an
/// existing file. The path, or why it could not be written.
fn save_secrets(
    home: &std::path::Path,
    app_id: &str,
    lines: &str,
) -> Result<std::path::PathBuf, String> {
    let dir = crate::client::AxlDir::new(home);
    dir.ensure().map_err(|e| e.to_string())?;
    let path = dir.root.join(format!("github-app-{app_id}.env"));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let mut file = open
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(lines.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// What to do when GitHub created the App but the server did not store it.
fn store_failed_message(
    e: &ClientError,
    app: &Conversion,
    app_id: &str,
    saved: Result<std::path::PathBuf, String>,
) -> String {
    let settings = format!("{}/settings/apps/{}", web_root(&app.html_url), app.slug);
    let kept = match saved {
        Ok(path) => format!(
            "Its secrets are saved in {} (readable only by you): set them on the server as \
             env vars, or fix the cause and send them again; delete the file afterwards.",
            path.display()
        ),
        Err(why) => format!(
            "Its secrets could not be saved ({why}): generate a new private key in the App's \
             settings ({settings})."
        ),
    };
    format!(
        "GitHub created the App {} ({app_id}), but the server did not store it: {e}. {kept} \
         Or delete the App at {settings} and run axl github app create again.",
        app.slug
    )
}

/// `https://github.com` from an App page such as `https://github.com/apps/axle-acme`.
fn web_root(html_url: &str) -> String {
    match html_url.find("/apps/") {
        Some(i) => html_url[..i].to_string(),
        None => html_url.trim_end_matches('/').to_string(),
    }
}

fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub async fn app_create(
    env: &mut GithubEnv<'_>,
    args: AppCreateArgs,
) -> Result<AppCreateOutcome, ClientError> {
    let f = crate::cli::flow::current();
    let client = OwnerClient::connect(env, args.no_browser).await?;
    let info: GithubInfo = decode("/v1/admin/github", client.get("/v1/admin/github").await?)?;
    if let Some(existing) = info.app.as_ref().filter(|_| !args.new_app) {
        f.say(
            notes(&mut *env.out, &mut *env.err, args.print),
            Level::Info,
            format!(
                "This server already has the GitHub App {} ({}): checking its settings with                  axl github app sync instead of creating a second App. Pass --new to create                  another",
                existing.app_id, existing.from
            ),
        );
        let synced = super::sync::sync_with(
            env,
            &client,
            super::AppSyncArgs {
                no_browser: args.no_browser,
                check: false,
                webhook_url: args.webhook_url.clone(),
            },
        )
        .await?;
        return Ok(AppCreateOutcome {
            app_id: existing.app_id.clone(),
            slug: synced.report.slug.clone(),
            stored: false,
            install_url: String::new(),
            synced: Some(synced),
        });
    }
    if !args.print && !info.secret_key {
        return Err(usage(
            "the server has no AXL_SECRET_KEY, so it cannot store the App: set it and restart \
             the server, or use --print to put the App's secrets in your own secret store",
        ));
    }
    let webhook_url = args
        .webhook_url
        .clone()
        .or(info.webhook_url.clone())
        .unwrap_or_else(|| format!("{}{WEBHOOK_PATH}", client.base()));
    let webhook_active = !is_loopback(&webhook_url);
    if !webhook_active {
        f.say(
            notes(&mut *env.out, &mut *env.err, args.print),
            Level::Warning,
            format!(
                "GitHub cannot reach {webhook_url}, so the App's webhook starts inactive; set \
                 AXL_GITHUB_WEBHOOK_URL or AXL_PUBLIC_URL on the server or pass --webhook-url, then turn it on in the App's settings"
            ),
        );
    }
    if !args.workflows {
        // Least privilege by default, but say what it costs before the App exists.
        f.say(
            notes(&mut *env.out, &mut *env.err, args.print),
            Level::Warning,
            "The App will not have Workflows permission, so it cannot merge PRs that change \
             .github/workflows/; pass --workflows if your projects' PRs do",
        );
    }
    let name = args
        .name
        .clone()
        .unwrap_or_else(|| format!("Axle {}", args.org.as_deref().unwrap_or("bot")));
    // The UI's address, never an AXL_GITHUB_WEBHOOK_URL host: it may serve only the webhook
    // path, and the App's setup and OAuth callbacks hang off this URL. An older server sends
    // no public_url; its webhook_url is AXL_PUBLIC_URL plus the path.
    let home_url = info
        .public_url
        .clone()
        .or_else(|| {
            info.webhook_url
                .as_deref()
                .filter(|_| !info.webhook_url_override)
                .and_then(|w| w.strip_suffix(WEBHOOK_PATH))
                .map(str::to_string)
        })
        .unwrap_or_else(|| client.base().to_string());
    let web_url = info.web_url.clone();
    let org = args.org.clone();
    let workflows = args.workflows;
    let (wh, wh_active) = (webhook_url.clone(), webhook_active);
    let callback = Callback::start(move |redirect, state| {
        let m = manifest(&name, &home_url, &wh, wh_active, redirect, workflows);
        form_page(&new_app_url(&web_url, org.as_deref(), state), &m)
    })
    .await?;
    let start = callback.url();
    f.say(
        notes(&mut *env.out, &mut *env.err, args.print),
        Level::Step,
        format!("Open {start} to create the App on GitHub, then click Create"),
    );
    env.hooks.open_url(&start, args.no_browser);
    let spinner = f.spinner("Waiting for GitHub");
    let code = match callback.code(env.hooks.callback_wait()).await {
        Ok(c) => {
            spinner.stop("GitHub created the App");
            c
        }
        Err(e) => {
            spinner.error("No answer from GitHub");
            return Err(e);
        }
    };
    let app = exchange(&info.api_url, &code).await?;
    let app_id = app.id.to_string();
    let install_url = format!("{}/installations/new", app.html_url.trim_end_matches('/'));
    let stored = if args.print {
        let _ = writeln!(env.out, "AXL_GITHUB_APP_ID={app_id}");
        let _ = writeln!(
            env.out,
            "AXL_GITHUB_APP_PRIVATE_KEY={}",
            quoted(app.pem.trim())
        );
        if let Some(s) = &app.webhook_secret {
            let _ = writeln!(env.out, "AXL_GITHUB_WEBHOOK_SECRET={s}");
        }
        if let Some(id) = &app.client_id {
            let _ = writeln!(env.out, "AXL_GITHUB_APP_CLIENT_ID={id}");
        }
        if let Some(secret) = &app.client_secret {
            let _ = writeln!(env.out, "AXL_GITHUB_APP_CLIENT_SECRET={secret}");
        }
        false
    } else {
        let spinner = f.spinner("Storing the App on the server");
        let answer = client
            .post(
                "/v1/admin/github/app",
                &json!({
                    "app_id": app_id,
                    "private_key": app.pem,
                    "webhook_secret": app.webhook_secret,
                    "client_id": app.client_id,
                    "client_secret": app.client_secret,
                }),
            )
            .await;
        let answer = match answer {
            Ok(a) => {
                spinner.stop("App stored");
                a
            }
            Err(e) => {
                spinner.error("The server did not store the App");
                // GitHub has created the App and hands its secrets out only once: keep them
                // so the owner can recover instead of starting over.
                let lines = env_lines(&app_id, &app);
                let saved = save_secrets(&env.home, &app_id, &lines);
                return Err(usage(store_failed_message(&e, &app, &app_id, saved)));
            }
        };
        f.say(
            env.out,
            Level::Success,
            format!(
                "Stored the GitHub App {} ({app_id}) on the server",
                app.slug
            ),
        );
        if answer["env_app"].as_bool() == Some(true) {
            f.say(
                env.out,
                Level::Warning,
                "AXL_GITHUB_APP_ID is set on the server and overrides the stored App: unset it to use this one",
            );
        }
        if answer["restart"].as_bool() == Some(true) {
            f.say(
                env.out,
                Level::Warning,
                "The server started without a GitHub credential that writes: restart it to start using the App",
            );
        }
        true
    };
    f.say(
        notes(&mut *env.out, &mut *env.err, args.print),
        Level::Step,
        format!("Install the App on the repositories of your projects: {install_url}"),
    );
    env.hooks.open_url(&install_url, args.no_browser);
    Ok(AppCreateOutcome {
        app_id,
        slug: app.slug,
        stored,
        install_url,
        synced: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_urls() {
        assert!(is_loopback("http://127.0.0.1:7420/v1/forge/github/webhook"));
        assert!(is_loopback("http://localhost/x"));
        assert!(is_loopback("http://[::1]:80/x"));
        assert!(!is_loopback(
            "https://axle.example.com/v1/forge/github/webhook"
        ));
    }

    #[test]
    fn form_page_escapes_the_manifest() {
        let page = form_page(
            "https://github.com/settings/apps/new?state=a&b",
            &json!({ "name": "a\"<b>" }),
        );
        assert!(page.contains("state=a&amp;b"));
        assert!(page.contains("&quot;a\\&quot;&lt;b&gt;&quot;"), "{page}");
    }

    #[test]
    fn quoted_keeps_the_pem_one_value() {
        assert_eq!(quoted("a'b"), "'a'\\''b'");
    }
}
