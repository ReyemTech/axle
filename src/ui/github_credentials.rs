//! Tokens → GitHub tokens: every credential the server uses for GitHub (the App,
//! the stored read and write tokens, the env tokens), adding or replacing a stored token,
//! removing one, and links that open GitHub's own token form pre-filled. A thin page over `service::forge_credentials::ForgeCredentialService`:
//! the same `check_pat`, `store_pat`, `revoke` and `list` the `axl github token` routes
//! (`http::forge_admin`) call.
//!
//! A secret never leaves the request that carried it: the page shows only a token's last 4
//! characters, the password field is never filled back in, and no error, log line or event
//! carries the token (the service's errors name a class and a reason, never the value).

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::SessionCtx;
use super::task_page::Stamp;
use super::views::{UiError, UiResult};
use crate::delivery::github::credentials::TokenPurpose;
use crate::delivery::github::permissions::token_form_permissions;
use crate::delivery::github::resolver::FORGE;
use crate::delivery::github::verify::RepoCheck;
use crate::http::AppState;
use crate::http::forge_admin::{checker, restart_needed};
use crate::service::forge_credentials::{
    ForgeCredentialError, ForgeCredentialService, error_class,
};
use crate::service::forge_status;
use crate::store::{CredentialPurpose, ForgeCredentialInfo, ForgeCredentialKind};

/// The section's anchor on the Tokens page (`/ui/tokens#github-credentials`); Settings keeps
/// an element with the same id, a line that links here.
pub const ANCHOR: &str = "github-credentials";

/// One repository's result from a token check.
pub struct RepoLine {
    pub repo: String,
    /// `ok`, `partial` or `unreachable` (styling only; `text` says it).
    pub tone: &'static str,
    pub text: String,
}

impl RepoLine {
    fn from_check(c: &RepoCheck) -> Self {
        if !c.visible {
            return Self {
                repo: c.repo.clone(),
                tone: "unreachable",
                text: match &c.error {
                    Some(e) => format!("Cannot reach it: {e}"),
                    None => "Cannot reach it".to_string(),
                },
            };
        }
        let mut parts = Vec::new();
        if !c.missing.is_empty() {
            parts.push(format!("Missing {}", c.missing.join(", ")));
        }
        if !c.unverified.is_empty() {
            parts.push(format!("Not confirmed: {}", c.unverified.join(", ")));
        }
        if let Some(e) = &c.error {
            parts.push(format!("Check incomplete: {e}"));
        }
        if parts.is_empty() {
            Self {
                repo: c.repo.clone(),
                tone: "ok",
                text: "Has every permission Axle needs".to_string(),
            }
        } else {
            Self {
                repo: c.repo.clone(),
                tone: "partial",
                text: parts.join("; "),
            }
        }
    }
}

/// A stored token the owner can remove, and what the confirm dialog says.
pub struct Removal {
    pub id: String,
    pub title: String,
    pub consequence: String,
}

/// One credential in the list.
pub struct CredentialRow {
    /// The row's element id.
    pub anchor: String,
    /// "GitHub App", "Read token", "Write (merge) token".
    pub title: &'static str,
    /// Where it comes from, in words.
    pub origin: String,
    /// Set by the server's environment (read-only here).
    pub env: bool,
    pub login: String,
    /// The last 4 characters of a token; `None` for the App.
    pub last4: Option<String>,
    pub expires: Option<Stamp>,
    /// When `check_pat` last ran for it, from the stored check.
    pub checked: Option<Stamp>,
    pub repos: Vec<RepoLine>,
    pub uses: Vec<String>,
    /// A state other than active, in words (`Invalid: …`).
    pub status: Option<String>,
    pub removal: Option<Removal>,
}

/// What an add (check, then store) found, shown above the form.
pub struct CheckResult {
    /// Whether the token was stored.
    pub stored: bool,
    pub headline: String,
    pub login: Option<String>,
    pub expires: Option<Stamp>,
    pub repos: Vec<RepoLine>,
    /// Repositories the token cannot see.
    pub unreachable: Vec<String>,
    /// Restart note, or why nothing was stored.
    pub note: Option<String>,
}

/// The section, on the page and alone as the answer to an htmx add.
#[derive(Template)]
#[template(path = "_github_credentials.html")]
pub struct GithubCredentialsView {
    pub anchor: &'static str,
    pub rows: Vec<CredentialRow>,
    /// Credentials stored for another forge or host, which this server does not use.
    pub others: Vec<CredentialRow>,
    /// This server's GitHub host (`AXL_GITHUB_API_URL`).
    pub host: String,
    /// The session's CSRF token.
    pub token: String,
    /// Whether a token can be stored (`AXL_SECRET_KEY` is set).
    pub can_store: bool,
    pub result: Option<CheckResult>,
    /// A line after a removal.
    pub flash: Option<String>,
    /// `review.request_as = pat` is set somewhere and no write token exists.
    pub review_fallback: bool,
    /// `review.request_as = pat` is set in your defaults or some project.
    pub review_pat: bool,
    /// "Create a … token on GitHub" links, read then write.
    pub create: Vec<CreateLink>,
}

impl askama::filters::HtmlSafe for GithubCredentialsView {}

/// A link that opens GitHub's new-token form for one role, pre-filled.
pub struct CreateLink {
    /// `read` or `write`, the add form's role.
    pub role: &'static str,
    pub label: &'static str,
    /// GitHub's fine-grained token form with name, description, expiry and permissions.
    pub href: String,
    /// The permissions it asks for, in words.
    pub why: &'static str,
    /// GitHub's classic token form with the `repo` scope, for an owner who cannot use a
    /// fine-grained token (an organization that disallows them).
    pub classic_href: String,
}

/// How long a pre-filled token lives, in days (GitHub accepts 1 to 366).
const CREATE_EXPIRES_IN: &str = "90";

/// The "Create a … token on GitHub" links for the GitHub that `api_url`
/// (`AXL_GITHUB_API_URL`) names: `https://api.github.com` opens github.com, a GitHub
/// Enterprise Server `https://ghe.example/api/v3` opens `https://ghe.example`.
///
/// The fine-grained form takes `name`, `description`, `expires_in` and one
/// `<permission>=<level>` per permission, as GitHub documents in "Pre-filling fine-grained
/// personal access token details using URL parameters". The permissions come from
/// [`token_form_permissions`], which `axl github token` uses too: no Checks (fine-grained
/// tokens cannot call the Checks API) and no Metadata (always granted). The classic form's `description` and `scopes` are not documented by
/// GitHub, but its form reads them.
pub fn create_links(api_url: &str) -> Vec<CreateLink> {
    let web = crate::delivery::github::verify::web_url(api_url);
    let web = web.trim_end_matches('/');
    let url = |path: &str, params: &[(&str, &str)]| {
        let base = format!("{web}{path}");
        reqwest::Url::parse_with_params(&base, params)
            .map(|u| u.to_string())
            .unwrap_or(base)
    };
    let fine = |name: &str, description: &str, merge: bool| {
        let mut params = vec![
            ("name", name),
            ("description", description),
            ("expires_in", CREATE_EXPIRES_IN),
        ];
        params.extend(token_form_permissions(merge, false));
        url("/settings/personal-access-tokens/new", &params)
    };
    let classic = |description: &str| {
        url(
            "/settings/tokens/new",
            &[("description", description), ("scopes", "repo")],
        )
    };
    vec![
        CreateLink {
            role: "read",
            label: "Create a read token on GitHub",
            href: fine(
                "Axle read",
                "Axle reads pull requests, contents, commit statuses and deployments",
                false,
            ),
            why: "Pull requests, contents, commit statuses and deployments: read.",
            classic_href: classic("Axle read"),
        },
        CreateLink {
            role: "write",
            label: "Create a write token on GitHub",
            href: fine(
                "Axle write",
                "Axle merges and retargets pull requests and posts review requests",
                true,
            ),
            why: "Contents and pull requests: write. Used to merge, retarget, and post review \
                  requests (review.request_as = pat).",
            classic_href: classic("Axle write"),
        },
    ]
}

/// The last 4 characters of a token's text.
fn last4_of(text: &str) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

/// The service over this state's resolver, or over an empty one when no GitHub credential
/// can exist here (listing still reads the store).
fn service(state: &AppState) -> ForgeCredentialService {
    match &state.credentials {
        Some(resolver) => {
            ForgeCredentialService::new(state.store.clone(), state.clock.clone(), resolver.clone())
        }
        None => checker(state),
    }
}

/// Whether any scope sets `review.request_as = pat`.
async fn review_as_pat(state: &AppState) -> UiResult<bool> {
    Ok(state
        .store
        .all_settings()
        .await?
        .iter()
        .any(|(_, r)| r.key == "review.request_as" && r.value.as_str() == Some("pat")))
}

fn purpose_title(p: CredentialPurpose) -> &'static str {
    match p {
        CredentialPurpose::Read => "Read token",
        CredentialPurpose::Merge => "Write (merge) token",
        CredentialPurpose::Any => "GitHub App",
    }
}

/// The checked-at time and per-repo results a stored token keeps (`TokenCheck::stored_json`).
fn stored_check(info: &ForgeCredentialInfo, now: OffsetDateTime) -> (Option<Stamp>, Vec<RepoLine>) {
    let Some(p) = info.permissions.as_ref() else {
        return (None, Vec::new());
    };
    let checked = p
        .get("checked_at")
        .and_then(Value::as_str)
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .map(|t| Stamp::new(now, t));
    let repos = p
        .get("repos")
        .and_then(|r| serde_json::from_value::<Vec<RepoCheck>>(r.clone()).ok())
        .unwrap_or_default()
        .iter()
        .map(RepoLine::from_check)
        .collect();
    (checked, repos)
}

const READ_USE: &str = "Reading pull requests, checks and deployments";
const WRITE_USE: &str = "Writing and merging";
const REVIEW_USE: &str = "Posting review requests when review.request_as = pat";

/// Loads the section: the credentials in the order the resolver tries them (App, stored,
/// env), and whether a token can be stored.
pub async fn load(
    state: &AppState,
    csrf: &str,
    result: Option<CheckResult>,
    flash: Option<String>,
) -> UiResult<GithubCredentialsView> {
    let svc = service(state);
    let now = state.clock.now();
    let listed = svc
        .list()
        .await
        .map_err(|e| UiError::Internal(format!("github credentials: {}", error_class(&e))))?;
    // The resolver reads only its own forge and host (`AXL_GITHUB_API_URL`): a credential
    // stored for another host serves nothing, so it never counts as current.
    let host = svc.resolver().host().to_string();
    let create = create_links(svc.resolver().api_url());
    let (stored, elsewhere): (Vec<ForgeCredentialInfo>, Vec<ForgeCredentialInfo>) = listed
        .into_iter()
        .partition(|c| c.forge == FORGE && c.host == host);
    let env = state.credentials.as_ref().map(|r| r.env_tokens().clone());
    let env_read = env.as_ref().and_then(|e| e.read.clone());
    let env_merge = env.as_ref().and_then(|e| e.merge.clone());
    let stored_pat = |p: CredentialPurpose| {
        stored
            .iter()
            .any(|c| c.kind == ForgeCredentialKind::Pat && c.purpose == p)
    };
    let has_stored_read = stored_pat(CredentialPurpose::Read);
    let has_stored_merge = stored_pat(CredentialPurpose::Merge);
    let review_pat = review_as_pat(state).await?;
    let mut rows = Vec::new();

    // The App: env or stored, no secret to show.
    let info = forge_status::info(state.credentials.as_deref(), &state.config, true).await;
    if let Some(app) = &info.app {
        let row = stored.iter().find(|c| c.kind == ForgeCredentialKind::App);
        rows.push(CredentialRow {
            anchor: "github-cred-app".into(),
            title: "GitHub App",
            origin: if app.from == "env" {
                "Set by the server's environment (AXL_GITHUB_APP_ID); change it there.".into()
            } else {
                "Stored in Axle with axl github app.".into()
            },
            env: app.from == "env",
            login: row
                .and_then(|r| r.account_login.clone())
                .map(|slug| format!("{slug}[bot] (App {})", app.app_id))
                .unwrap_or_else(|| format!("App {}", app.app_id)),
            last4: None,
            expires: None,
            checked: None,
            repos: Vec::new(),
            uses: vec![
                "Reading and writing wherever one of its installations covers the repository \
                 (tried first)"
                    .into(),
            ],
            status: None,
            removal: None,
        });
    }

    // Stored tokens, read then write.
    let mut pats: Vec<&ForgeCredentialInfo> = stored
        .iter()
        .filter(|c| c.kind == ForgeCredentialKind::Pat)
        .collect();
    pats.sort_by_key(|c| c.purpose != CredentialPurpose::Read);
    for c in pats {
        let (checked, repos) = stored_check(c, now);
        let merge = c.purpose == CredentialPurpose::Merge;
        let mut uses = vec![if merge {
            format!(
                "{WRITE_USE} where the App does not cover the repository, or where \
                 delivery.write_credential = pat"
            )
        } else {
            format!("{READ_USE} where the App does not cover the repository")
        }];
        if merge {
            uses.push(if review_pat {
                REVIEW_USE.to_string()
            } else {
                format!("{REVIEW_USE} (no scope sets it now)")
            });
        }
        let last4 = c.last4.clone().unwrap_or_default();
        let title = purpose_title(c.purpose);
        let consequence = match (merge, env_merge.is_some(), env_read.is_some()) {
            (true, false, _) if review_pat => {
                "Axle stops using it at once and writes with the GitHub App only. \
                 review.request_as is pat, and no other write token is set, so review requests \
                 will then be posted with the GitHub App."
                    .to_string()
            }
            (true, false, _) => {
                "Axle stops using it at once and writes with the GitHub App only.".to_string()
            }
            (true, true, _) => "Axle stops using it at once and falls back to \
                                AXL_GITHUB_MERGE_TOKEN."
                .to_string(),
            (false, _, true) => {
                "Axle stops using it at once and falls back to AXL_GITHUB_TOKEN.".to_string()
            }
            (false, _, false) => {
                "Axle stops using it at once and reads with the GitHub App only.".to_string()
            }
        };
        rows.push(CredentialRow {
            anchor: format!("github-cred-{}", c.id),
            title,
            origin: format!("Stored in Axle by {}.", c.created_by),
            env: false,
            login: c.account_login.clone().unwrap_or_else(|| "unknown".into()),
            last4: Some(last4.clone()),
            expires: c.expires_at.map(|t| Stamp::new(now, t)),
            checked,
            repos,
            uses,
            status: (c.status.as_str() != "active").then(|| match &c.status_reason {
                Some(r) => format!("{}: {r}", c.status.as_str()),
                None => c.status.as_str().to_string(),
            }),
            removal: Some(Removal {
                id: c.id.to_string(),
                title: format!("Remove the {} ending {last4}?", title.to_lowercase()),
                consequence,
            }),
        });
    }

    // Env tokens: shown, never changed here.
    for (purpose, var, token, shadowed) in [
        (
            CredentialPurpose::Read,
            "AXL_GITHUB_TOKEN",
            env_read.as_ref(),
            has_stored_read,
        ),
        (
            CredentialPurpose::Merge,
            "AXL_GITHUB_MERGE_TOKEN",
            env_merge.as_ref(),
            has_stored_merge,
        ),
    ] {
        let Some(token) = token else { continue };
        let merge = purpose == CredentialPurpose::Merge;
        let mut uses = if shadowed {
            vec![format!(
                "Not used while a stored {} is set",
                purpose_title(purpose).to_lowercase()
            )]
        } else if merge {
            vec![format!(
                "{WRITE_USE} where neither the App nor a stored write token covers the repository"
            )]
        } else {
            vec![format!(
                "{READ_USE} where neither the App nor a stored read token covers the repository"
            )]
        };
        if merge && !shadowed {
            uses.push(if review_pat {
                REVIEW_USE.to_string()
            } else {
                format!("{REVIEW_USE} (no scope sets it now)")
            });
        }
        rows.push(CredentialRow {
            anchor: format!("github-env-{}", purpose.as_str()),
            title: purpose_title(purpose),
            origin: format!("Set by the server's environment ({var}); change it there."),
            env: true,
            login: "Not read: Axle checks only the tokens stored here".into(),
            last4: Some(last4_of(token.expose())),
            expires: None,
            checked: None,
            repos: Vec::new(),
            uses,
            status: None,
            removal: None,
        });
    }

    // Credentials stored for another forge or host: listed apart, removable, never used.
    let others = elsewhere
        .iter()
        .map(|c| {
            let title = purpose_title(c.purpose);
            let last4 = c.last4.clone();
            let label = match &last4 {
                Some(l) => format!("the {} for {} ending {l}", title.to_lowercase(), c.host),
                None => format!("the {} for {}", title.to_lowercase(), c.host),
            };
            CredentialRow {
                anchor: format!("github-cred-{}", c.id),
                title,
                origin: format!(
                    "Stored for {} ({}), not this server's GitHub ({host}).",
                    c.host, c.forge
                ),
                env: false,
                login: c.account_login.clone().unwrap_or_else(|| "unknown".into()),
                last4,
                expires: c.expires_at.map(|t| Stamp::new(now, t)),
                checked: None,
                repos: Vec::new(),
                uses: vec![format!(
                    "Not used: this server talks to {host} (AXL_GITHUB_API_URL)"
                )],
                status: None,
                removal: (c.kind == ForgeCredentialKind::Pat).then(|| Removal {
                    id: c.id.to_string(),
                    title: format!("Remove {label}?"),
                    consequence: format!(
                        "Nothing changes on {host}: Axle does not use it. Its sealed value is \
                         wiped."
                    ),
                }),
            }
        })
        .collect();

    let can_store = state
        .credentials
        .as_ref()
        .is_some_and(|r| r.secret_key().is_some());
    Ok(GithubCredentialsView {
        anchor: ANCHOR,
        rows,
        others,
        host,
        token: csrf.to_string(),
        can_store,
        result,
        flash,
        review_fallback: review_pat && !has_stored_merge && env_merge.is_none(),
        review_pat,
        create,
    })
}

#[derive(Deserialize)]
pub struct AddForm {
    #[serde(default)]
    role: String,
    /// The token. Never echoed, logged or kept.
    #[serde(default)]
    pat: String,
}

/// Why an add failed, in words (no secret: the service's errors never carry the token).
fn failure(e: &ForgeCredentialError) -> String {
    match e {
        ForgeCredentialError::Rejected => {
            "GitHub rejected the token: it is mistyped, expired or revoked.".into()
        }
        ForgeCredentialError::NoSecretKey => {
            "Storing a token needs AXL_SECRET_KEY on the server.".into()
        }
        ForgeCredentialError::Store(_) => {
            "The token could not be saved; the server log says why.".into()
        }
        e => format!("{e} ({}).", error_class(e)),
    }
}

fn refused(headline: &str, note: String) -> CheckResult {
    CheckResult {
        stored: false,
        headline: headline.to_string(),
        login: None,
        expires: None,
        repos: Vec::new(),
        unreachable: Vec::new(),
        note: Some(note),
    }
}

/// Checks the token against every project repository, then stores it: what the CLI's
/// `POST /v1/admin/github/tokens` does.
async fn check_and_store(state: &AppState, form: AddForm) -> CheckResult {
    let purpose = match form.role.trim() {
        "read" => TokenPurpose::Read,
        "write" | "merge" => TokenPurpose::Merge,
        _ => return refused("Not stored.", "Choose read or write.".into()),
    };
    let text = form.pat.trim().to_string();
    drop(form);
    if text.is_empty() {
        return refused("Not stored.", "Paste a token first.".into());
    }
    let can_store = state
        .credentials
        .as_ref()
        .is_some_and(|r| r.secret_key().is_some());
    if !can_store {
        return refused(
            "Not stored.",
            "Storing a token needs AXL_SECRET_KEY on the server. Nothing was sent to GitHub."
                .into(),
        );
    }
    let svc = service(state);
    let repos = match forge_status::project_repos(&*state.store).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("axl: ui: github token: project repos: {e}");
            return refused(
                "Not stored.",
                "The project repositories could not be read; the server log says why.".into(),
            );
        }
    };
    let token = SecretString::from(text);
    let check = match svc.check_pat(purpose, &token, &repos).await {
        Ok(c) => c,
        Err(e) => return refused("Not stored: the check failed.", failure(&e)),
    };
    let now = state.clock.now();
    let restart = restart_needed(state, purpose == TokenPurpose::Merge);
    let role = match purpose {
        TokenPurpose::Read => "read token",
        TokenPurpose::Merge => "write (merge) token",
    };
    let lines: Vec<RepoLine> = check.repos.iter().map(RepoLine::from_check).collect();
    let unreachable: Vec<String> = check
        .repos
        .iter()
        .filter(|c| !c.visible)
        .map(|c| c.repo.clone())
        .collect();
    match svc
        .store_pat(purpose, token, "owner", Some(check.stored_json(now)))
        .await
    {
        Ok(info) => CheckResult {
            stored: true,
            headline: format!(
                "Stored as the {role} for {}, ending {}.",
                check.login,
                info.last4.unwrap_or_default()
            ),
            login: Some(check.login),
            expires: check.expires_at.map(|t| Stamp::new(now, t)),
            repos: lines,
            unreachable,
            note: restart.then(|| {
                "The server uses it from its next restart: it started without this kind of \
                 GitHub credential."
                    .to_string()
            }),
        },
        Err(e) => {
            // A store error names the table or query, never the token.
            if let ForgeCredentialError::Store(se) = &e {
                eprintln!("axl: ui: github token: store: {se}");
            }
            refused("Not stored.", failure(&e))
        }
    }
}

/// `POST /ui/settings/github/tokens`: `role` (`read` or `write`) and `pat`. With htmx it
/// answers with the section; without, with the whole Tokens page showing the result. The token is never written back into either.
pub async fn add_token(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Form(form): Form<AddForm>,
) -> UiResult<Response> {
    let result = check_and_store(&state, form).await;
    let mut res = if super::transport::is_item_request(&headers) {
        let view = load(&state, &session.csrf, Some(result), None).await?;
        Html(view.render()?).into_response()
    } else {
        let panel = super::connect::idle_panel(&state, &headers);
        super::admin::tokens_page_with(
            &state,
            session,
            panel,
            Some(result),
            axum::http::StatusCode::OK,
        )
        .await?
    };
    // The answer to a POST that carried a token: never kept by a cache.
    res.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(res)
}

/// `POST /ui/settings/github/credentials/{id}/remove`: revokes a stored token (its sealed
/// value is wiped), then back to the section.
pub async fn remove_token(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id: Uuid = id
        .trim()
        .parse()
        .map_err(|_| UiError::NotFound("No such stored token."))?;
    let svc = service(&state);
    let rows = svc
        .list()
        .await
        .map_err(|e| UiError::Internal(format!("github credentials: {}", error_class(&e))))?;
    let Some(row) = rows
        .iter()
        .find(|c| c.id == id && c.kind == ForgeCredentialKind::Pat)
    else {
        return Err(UiError::NotFound("No such stored token."));
    };
    let what = format!(
        "Removed the {} ending {}.",
        purpose_title(row.purpose).to_lowercase(),
        row.last4.clone().unwrap_or_default()
    );
    match svc.revoke(id).await {
        Ok(true) => {}
        Ok(false) => return Err(UiError::NotFound("No such stored token.")),
        Err(e) => {
            return Err(UiError::Internal(format!(
                "github credentials: revoke: {}",
                error_class(&e)
            )));
        }
    }
    if super::transport::is_item_request(&headers) {
        let view = load(&state, &session.csrf, None, Some(what)).await?;
        return Ok(Html(view.render()?).into_response());
    }
    Ok(Redirect::to(&format!("/ui/tokens#{ANCHOR}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::create_links;

    #[test]
    fn create_links_for_github_com() {
        let links = create_links("https://api.github.com");
        assert_eq!(links.len(), 2);
        let read = &links[0];
        assert_eq!(read.role, "read");
        assert!(
            read.href
                .starts_with("https://github.com/settings/personal-access-tokens/new?"),
            "{}",
            read.href
        );
        for want in [
            "name=Axle+read",
            "expires_in=90",
            "pull_requests=read",
            "contents=read",
            "statuses=read",
            "deployments=read",
        ] {
            assert!(
                read.href.contains(want),
                "{want} missing from {}",
                read.href
            );
        }
        assert!(!read.href.contains("=write"), "{}", read.href);
        assert_eq!(
            read.classic_href,
            "https://github.com/settings/tokens/new?description=Axle+read&scopes=repo"
        );
        let write = &links[1];
        assert_eq!(write.role, "write");
        for want in ["name=Axle+write", "contents=write", "pull_requests=write"] {
            assert!(
                write.href.contains(want),
                "{want} missing from {}",
                write.href
            );
        }
    }

    /// The `<permission>=<level>` pairs of a token template URL, without the form's own
    /// fields (name, description, expiry, resource owner).
    fn permission_params(href: &str) -> Vec<(String, String)> {
        let mut perms: Vec<(String, String)> = reqwest::Url::parse(href)
            .unwrap()
            .query_pairs()
            .filter(|(k, _)| {
                !matches!(
                    k.as_ref(),
                    "name" | "description" | "expires_in" | "target_name"
                )
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        perms.sort();
        perms
    }

    #[test]
    fn create_links_match_the_cli_token_url() {
        use crate::cli::github::token_template_url;
        let links = create_links("https://api.github.com");
        let cli_read = token_template_url("https://github.com", false, false, None);
        let cli_merge = token_template_url("https://github.com", true, false, None);
        for (ui, cli) in [(&links[0].href, &cli_read), (&links[1].href, &cli_merge)] {
            let ui_perms = permission_params(ui);
            assert!(!ui_perms.is_empty(), "{ui}");
            assert_eq!(ui_perms, permission_params(cli), "{ui} vs {cli}");
            for href in [ui, cli] {
                assert!(
                    permission_params(href).iter().all(|(k, _)| k != "checks"),
                    "{href}"
                );
                assert!(!href.contains("checks="), "{href}");
            }
        }
    }

    #[test]
    fn create_links_for_enterprise_server() {
        for api in ["https://ghe.example/api/v3", "https://ghe.example/api/v3/"] {
            let links = create_links(api);
            assert!(
                links[0]
                    .href
                    .starts_with("https://ghe.example/settings/personal-access-tokens/new?"),
                "{}",
                links[0].href
            );
            assert!(
                links[1]
                    .classic_href
                    .starts_with("https://ghe.example/settings/tokens/new?"),
                "{}",
                links[1].classic_href
            );
        }
    }
}
