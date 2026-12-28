//! Generic delivery signals in the UI: a project's release and deploy sources, its required
//! environment, the webhook secret block and the signal log on the Projects page, and the
//! release / deploy chips of a card. Every value a signal carried is rendered as text, and a
//! link is made only of an `https` URL.

use std::collections::HashMap;

use axum::Extension;
use axum::extract::{Path, RawForm, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use time::OffsetDateTime;

use super::SessionCtx;
use super::task_page::Stamp;
use super::views::{UiError, UiResult, ago};
use crate::domain::{
    DeliverySignal, DeliveryStage, DeploySource, Project, ProjectDelivery, ProjectId,
    ReleaseSource, TaskEventKind, TaskId, TaskStageRow,
};
use crate::http::AppState;
use crate::service::delivery::DeliveryError;
use crate::service::delivery::hooks::HookStatus;
use crate::store::{Store, StoreResult};

/// How many signals the project's panel lists.
pub const SIGNALS_SHOWN: u32 = 10;

/// One `<option>` of a source select.
pub struct SourceOption {
    pub value: &'static str,
    pub label: &'static str,
    pub on: bool,
}

/// The release source options: GitHub releases and GitHub tags for a `github.com` project
/// (`github`), then Generic only and None.
pub fn release_options(current: ReleaseSource, github: bool) -> Vec<SourceOption> {
    let mut out = Vec::new();
    if github {
        out.push(("github_releases", "GitHub releases"));
        out.push(("github_tags", "GitHub tags"));
    }
    out.push(("generic", "Generic only"));
    out.push(("none", "None"));
    out.into_iter()
        .map(|(value, label)| SourceOption {
            value,
            label,
            on: value == current.as_str(),
        })
        .collect()
}

/// The deploy source options, as `release_options`.
pub fn deploy_options(current: DeploySource, github: bool) -> Vec<SourceOption> {
    let mut out = Vec::new();
    if github {
        out.push(("github_deployments", "GitHub deployments"));
    }
    out.push(("generic", "Generic only"));
    out.push(("none", "None"));
    out.into_iter()
        .map(|(value, label)| SourceOption {
            value,
            label,
            on: value == current.as_str(),
        })
        .collect()
}

/// A release source the form may set: a GitHub one only for a `github.com` project.
pub fn parse_release(v: &str, github: bool) -> Option<ReleaseSource> {
    release_options(ReleaseSource::None, github)
        .iter()
        .any(|o| o.value == v)
        .then(|| v.parse().ok())
        .flatten()
}

/// A deploy source the form may set, as `parse_release`.
pub fn parse_deploy(v: &str, github: bool) -> Option<DeploySource> {
    deploy_options(DeploySource::None, github)
        .iter()
        .any(|o| o.value == v)
        .then(|| v.parse().ok())
        .flatten()
}

/// A secret just created or rotated, shown on the page that answers the POST and never
/// again.
pub struct FreshSecret {
    pub project: ProjectId,
    pub url: String,
    pub secret: String,
}

/// The webhook block of a project's Delivery panel.
pub struct WebhookView {
    /// `false` without `AXL_SECRET_KEY`: the block is one sentence.
    pub enabled: bool,
    pub status: Option<HookStatusView>,
    /// The delivery URL, the task hook URL and the secret, on the page that created or
    /// rotated it.
    pub fresh: Option<(String, String, String)>,
}

pub struct HookStatusView {
    /// `None` without a public address: the panel says to set `AXL_PUBLIC_URL`.
    pub url: Option<String>,
    /// `POST /hooks/task/{hook_id}`: the same hook and secret, for `work.triggers`.
    pub task_url: Option<String>,
    pub fingerprint: String,
    pub since: Stamp,
}

/// One row of the project's signal log.
pub struct SignalRow {
    pub kind: &'static str,
    pub version: String,
    pub environment: Option<String>,
    pub source: &'static str,
    pub outcome: &'static str,
    /// `signal-<outcome>`, the chip's kind.
    pub chip: String,
    pub matched: u32,
    pub age: Stamp,
}

/// What the Projects page adds to a project's Delivery panel.
pub struct SignalPanel {
    /// A `github.com` project: the GitHub sources and the tag prefix are offered.
    pub github: bool,
    pub release: Vec<SourceOption>,
    /// The tag prefix, or empty.
    pub tag_pattern: String,
    pub deploy: Vec<SourceOption>,
    pub environment: String,
    pub webhook: WebhookView,
    pub signals: Vec<SignalRow>,
}

impl SignalPanel {
    pub async fn of(
        state: &AppState,
        project: &Project,
        d: &ProjectDelivery,
        fresh: Option<&FreshSecret>,
        now: OffsetDateTime,
    ) -> UiResult<Self> {
        let status = state
            .delivery
            .hook_status(project)
            .await
            .map_err(|e| UiError::Internal(e.to_string()))?
            .map(|h: HookStatus| HookStatusView {
                task_url: h.url.as_deref().map(task_hook_url),
                url: h.url,
                fingerprint: h.fingerprint,
                since: Stamp::new(now, h.rotated_at.unwrap_or(h.created_at)),
            });
        let signals = state
            .store
            .recent_signals(project.id, SIGNALS_SHOWN)
            .await?
            .into_iter()
            .map(|s| signal_row(&s, now))
            .collect();
        let github = crate::delivery::links::is_github_key(&project.key);
        Ok(Self {
            github,
            release: release_options(d.release_source, github),
            tag_pattern: d.tag_pattern.clone().unwrap_or_default(),
            deploy: deploy_options(d.deploy_source, github),
            environment: d.required_environment.clone(),
            webhook: WebhookView {
                enabled: state.delivery.webhooks_enabled(),
                status,
                fresh: fresh
                    .filter(|f| f.project == project.id)
                    .map(|f| (f.url.clone(), task_hook_url(&f.url), f.secret.clone())),
            },
            signals,
        })
    }
}

/// The task hook URL of a delivery hook URL: the same hook id under `/hooks/task/`.
fn task_hook_url(delivery_url: &str) -> String {
    delivery_url.replacen("/hooks/delivery/", "/hooks/task/", 1)
}

fn signal_row(s: &DeliverySignal, now: OffsetDateTime) -> SignalRow {
    SignalRow {
        kind: s.kind.as_str(),
        version: s.version.clone().unwrap_or_default(),
        environment: s.environment.clone(),
        source: s.source.as_str(),
        outcome: s.outcome.as_str(),
        chip: format!("signal-{}", s.outcome.as_str()),
        matched: s.matched,
        age: Stamp::new(now, s.received_at),
    }
}

/// A chip that links when its URL is `https`.
#[derive(Clone)]
pub struct LinkChip {
    pub text: String,
    pub href: Option<String>,
}

/// `url` when it is an `https` address (stored values are checked again before linking).
fn https(url: Option<&serde_json::Value>) -> Option<String> {
    url.and_then(|u| u.as_str())
        .filter(|u| u.starts_with("https://") && crate::delivery::signal::check_url(u).is_ok())
        .map(str::to_string)
}

/// The release and deploy chips of a card, from the task's stages and history.
#[derive(Default)]
pub struct ShipChips {
    /// `v1.4.2`, linking to the release.
    pub release: Option<LinkChip>,
    /// `deployed production 20m ago`, linking to the deploy.
    pub deployed: Option<LinkChip>,
    /// `deployed staging`: a deploy to another environment while production is awaited.
    pub other: Option<String>,
    /// The versions its subtasks were released in (`v0.1.9`, shown as `v0.1.9 (subtask)`),
    /// newest first, at most `SUBTASK_VERSIONS_SHOWN`; see `SubtaskVersions`.
    pub subtasks: Vec<LinkChip>,
    /// How many more subtask versions there are than `subtasks` shows ("and 2 more").
    pub subtasks_more: usize,
}

impl ShipChips {
    /// Reads them for a task at `stage` (nothing before Merged: no query at all).
    pub async fn of(
        store: &dyn Store,
        task: TaskId,
        stage: Option<DeliveryStage>,
        now: OffsetDateTime,
    ) -> StoreResult<Self> {
        if stage < Some(DeliveryStage::Merged) {
            return Ok(Self::default());
        }
        let rows = if stage >= Some(DeliveryStage::Released) {
            store.task_stages(task).await?
        } else {
            Vec::new()
        };
        let mut chips = Self::from_rows(&rows, now);
        if chips.deployed.is_none() {
            let notes = store
                .task_events_page(task, Some(TaskEventKind::EnvironmentDeployed), None, 1)
                .await?;
            chips.other = notes
                .first()
                .and_then(|e| e.payload.as_ref())
                .and_then(|p| p.get("environment"))
                .and_then(|e| e.as_str())
                .map(|e| format!("deployed {e}"));
        }
        Ok(chips)
    }

    /// `of` for every `(task, stage)` of `tasks`, in at most two reads whatever their
    /// number: the stages of those released, then the newest deploy note of those that
    /// show no deploy. The board decorates many cards at once.
    pub async fn of_many(
        store: &dyn Store,
        tasks: &[(TaskId, Option<DeliveryStage>)],
        now: OffsetDateTime,
    ) -> StoreResult<std::collections::HashMap<TaskId, Self>> {
        let merged: Vec<(TaskId, Option<DeliveryStage>)> = tasks
            .iter()
            .copied()
            .filter(|(_, stage)| *stage >= Some(DeliveryStage::Merged))
            .collect();
        let released: Vec<TaskId> = merged
            .iter()
            .filter(|(_, stage)| *stage >= Some(DeliveryStage::Released))
            .map(|(t, _)| *t)
            .collect();
        let rows = if released.is_empty() {
            Vec::new()
        } else {
            store.task_stages_of(&released).await?
        };
        let mut out: std::collections::HashMap<TaskId, Self> = merged
            .iter()
            .map(|(t, _)| {
                let own: Vec<TaskStageRow> =
                    rows.iter().filter(|r| r.task_id == *t).cloned().collect();
                (*t, Self::from_rows(&own, now))
            })
            .collect();
        let undeployed: Vec<TaskId> = out
            .iter()
            .filter(|(_, c)| c.deployed.is_none())
            .map(|(t, _)| *t)
            .collect();
        if !undeployed.is_empty() {
            for e in store
                .latest_task_events(&undeployed, TaskEventKind::EnvironmentDeployed)
                .await?
            {
                if let Some(c) = out.get_mut(&e.task_id) {
                    c.other = e
                        .payload
                        .as_ref()
                        .and_then(|p| p.get("environment"))
                        .and_then(|e| e.as_str())
                        .map(|e| format!("deployed {e}"));
                }
            }
        }
        Ok(out)
    }

    fn from_rows(rows: &[TaskStageRow], now: OffsetDateTime) -> Self {
        let detail = |stage| {
            rows.iter()
                .find(|r| r.stage == stage && !r.implied)
                .and_then(|r| r.detail.as_ref().map(|d| (r, d)))
        };
        let release = detail(DeliveryStage::Released).and_then(|(_, d)| {
            let v = d.get("version")?.as_str()?;
            Some(LinkChip {
                text: v.to_string(),
                href: https(d.get("url")),
            })
        });
        let deployed = detail(DeliveryStage::Deployed).map(|(r, d)| {
            let env = d
                .get("environment")
                .and_then(|e| e.as_str())
                .unwrap_or("production");
            LinkChip {
                text: format!("deployed {env} {}", ago(now, r.reached_at)),
                href: https(d.get("url")),
            }
        });
        Self {
            release,
            deployed,
            other: None,
            subtasks: Vec::new(),
            subtasks_more: 0,
        }
    }
}

/// How many subtask versions a card shows before "and N more".
pub const SUBTASK_VERSIONS_SHOWN: usize = 2;

/// The versions the direct subtasks of some cards were released in, read with one query:
/// per parent, one chip per distinct version, newest first. A subtask's release is otherwise
/// invisible on the board, which shows top-level cards only.
#[derive(Default)]
pub struct SubtaskVersions(HashMap<TaskId, Vec<LinkChip>>);

impl SubtaskVersions {
    pub async fn of(store: &dyn Store, parents: &[TaskId]) -> StoreResult<Self> {
        let mut out: HashMap<TaskId, Vec<LinkChip>> = HashMap::new();
        // Newest first from the store, so the first row of a version is its newest release.
        for (parent, row) in store.subtask_releases(parents).await? {
            let Some(d) = row.detail.as_ref() else {
                continue;
            };
            let Some(version) = d.get("version").and_then(|v| v.as_str()) else {
                continue;
            };
            let chips = out.entry(parent).or_default();
            if chips.iter().all(|c| c.text != version) {
                chips.push(LinkChip {
                    text: version.to_string(),
                    href: https(d.get("url")),
                });
            }
        }
        Ok(Self(out))
    }

    /// Puts `parent`'s subtask versions on its chips, leaving out the parent's own version
    /// (already its release chip) and capping at `SUBTASK_VERSIONS_SHOWN`.
    pub fn apply(&self, parent: TaskId, chips: &mut ShipChips) {
        let own = chips.release.as_ref().map(|r| r.text.as_str());
        let mut versions: Vec<LinkChip> = self
            .0
            .get(&parent)
            .into_iter()
            .flatten()
            .filter(|c| Some(c.text.as_str()) != own)
            .cloned()
            .collect();
        chips.subtasks_more = versions.len().saturating_sub(SUBTASK_VERSIONS_SHOWN);
        versions.truncate(SUBTASK_VERSIONS_SHOWN);
        chips.subtasks = versions;
    }
}

/// What a Released or Deployed timeline row adds: `v1.4.2` or `production v1.4.2`, and the
/// release or deploy link.
pub fn stage_detail(row: &TaskStageRow) -> Option<LinkChip> {
    if row.implied {
        return None;
    }
    let d = row.detail.as_ref()?;
    let version = d.get("version").and_then(|v| v.as_str())?;
    let text = match (row.stage, d.get("environment").and_then(|e| e.as_str())) {
        (DeliveryStage::Deployed, Some(env)) => format!("{env} {version}"),
        _ => version.to_string(),
    };
    Some(LinkChip {
        text,
        href: https(d.get("url")),
    })
}

fn bad(message: String) -> Response {
    (StatusCode::BAD_REQUEST, message).into_response()
}

async fn project_of(state: &AppState, id: &str) -> UiResult<Project> {
    let id: ProjectId = id
        .parse()
        .map_err(|_| UiError::NotFound("No such project."))?;
    state
        .store
        .get_project(id)
        .await?
        .ok_or(UiError::NotFound("No such project."))
}

/// The project's page with a just-made secret on it; never cached.
async fn with_secret(
    state: AppState,
    session: SessionCtx,
    project: &Project,
    made: Result<(String, String), DeliveryError>,
) -> UiResult<Response> {
    let (url, secret) = match made {
        Ok(m) => m,
        Err(e @ (DeliveryError::NoSecretKey | DeliveryError::NoHook)) => {
            return Ok(bad(e.to_string()));
        }
        Err(DeliveryError::NoPublicUrl(e)) => return Ok(bad(e.to_string())),
        Err(e) => return Err(UiError::Internal(e.to_string())),
    };
    let fresh = FreshSecret {
        project: project.id,
        url,
        secret,
    };
    let mut res = super::projects::render_detail(
        &state,
        &session,
        project,
        Some(&fresh),
        &Default::default(),
        None,
    )
    .await?;
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(res)
}

/// `POST /ui/projects/{id}/hook` (`csrf`): creates the project's signing secret and shows
/// it once, with the webhook URL.
pub async fn create_hook(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    RawForm(_): RawForm,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    let made = state.delivery.create_hook(&project).await;
    with_secret(state, session, &project, made).await
}

/// `POST /ui/projects/{id}/hook/rotate` (`csrf`): a new secret, same URL, shown once.
pub async fn rotate_hook(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    RawForm(_): RawForm,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    let made = state.delivery.rotate_hook(&project).await;
    with_secret(state, session, &project, made).await
}

/// `POST /ui/projects/{id}/hook/delete` (`csrf`): removes the webhook; its URL stops
/// answering.
pub async fn delete_hook(
    State(state): State<AppState>,
    Path(id): Path<String>,
    RawForm(_): RawForm,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    match state.delivery.delete_hook(&project).await {
        Ok(_) => Ok(
            axum::response::Redirect::to(&format!("/ui/projects/{}#webhook", project.id))
                .into_response(),
        ),
        Err(e @ DeliveryError::NoSecretKey) => Ok(bad(e.to_string())),
        Err(e) => Err(UiError::Internal(e.to_string())),
    }
}
