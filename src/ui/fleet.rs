//! Fleets in the web UI (plan `2026-12-21-fleets-2-run-queue-and-node.md` §8): the Fleet
//! page (`/ui/fleet`: nodes, runs and **Connect a node**), the run page (`/ui/runs/{id}`),
//! the task page's Fleet panel (**Run on fleet** and the task's runs), and their actions:
//! Drain, Undrain and Remove a node, Cancel run and Retry. Every state is a word beside its
//! glyph; every action is a labelled button posting with CSRF.
//!
//! A node's enrollment code is rendered once, in the response to the POST that creates it,
//! as the Connect a machine code is (`ui::connect`).

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::task_page::Stamp;
use super::views::{Labels, UiError, UiResult, html};
use crate::domain::{EnrollmentPurpose, FleetNodeId, FleetRunId, Task, TaskId, TaskStatus};
use crate::events::Event;
use crate::http::AppState;
use crate::service::fleet::FleetError;
use crate::service::fleet_credentials::{VaultBindings, harness_ready, on_api_key};
use crate::shared::fleet::HARNESSES;
use crate::store::{
    FleetNode, FleetRun, NodeStatus, RunFilter, RunOutcome, RunStatus, StoreResult, run_short,
};

/// Most ended runs the Fleet page lists.
const RECENT_RUNS: u32 = 50;
/// Most live runs one read takes (queued and running together).
const LIVE_RUNS: u32 = 500;
/// Most runs the task page lists.
const TASK_RUNS: u32 = 20;
/// Most log lines the run page shows.
const LOG_LINES: u32 = 2000;
/// Longest node name: a machine name.
const NAME_MAX: usize = 64;
/// Who the web UI records as asking for a run or cancelling one.
const BY_HUMAN: &str = "human";
/// Whether this release ships `axl node` (enroll, run, the service unit). Without it a node
/// code could not be used, so Connect a node mints none and says why instead.
pub const NODE_CLI_AVAILABLE: bool = true;
/// A run page keeps refreshing this long after its run ended while its outcome is unrecorded
/// (settlement runs apart from the node's finish).
const SETTLE_POLL: time::Duration = time::Duration::minutes(10);

/// A harness's name in words.
pub fn harness_name(h: &str) -> &str {
    match h {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        other => other,
    }
}

/// A run's status as a signal aspect and its word.
pub fn run_state(s: RunStatus) -> (&'static str, &'static str) {
    match s {
        RunStatus::Queued => ("queued", "Queued"),
        RunStatus::Claimed => ("live", "Claimed"),
        RunStatus::Preparing => ("live", "Preparing"),
        RunStatus::Running => ("live", "Running"),
        RunStatus::Finished => ("done", "Finished"),
        RunStatus::Failed => ("blocked", "Failed"),
        RunStatus::Lost => ("blocked", "Lost: its node went quiet"),
        RunStatus::Cancelled => ("cancelled", "Cancelled"),
        RunStatus::TimedOut => ("blocked", "Timed out"),
    }
}

/// What a run that ended did to its task, in words.
pub fn outcome_words(o: RunOutcome) -> &'static str {
    match o {
        RunOutcome::Completed => "Completed the task",
        RunOutcome::PlanSubmitted => "Submitted a plan",
        RunOutcome::Blocked => "Blocked the task",
        RunOutcome::Released => "Released the task",
        RunOutcome::NoProgress => "No progress",
    }
}

fn purpose_words(run: &FleetRun) -> &'static str {
    match run.purpose {
        crate::store::RunPurpose::Plan => "plan",
        crate::store::RunPurpose::Work => "work",
        crate::store::RunPurpose::Followup => "follow-up",
    }
}

/// A node's permission profile in words.
fn profile_words(p: &str) -> String {
    match p {
        "sandboxed" => "Sandboxed: edits and listed commands only".to_string(),
        "full" => "Full: no prompts, no sandbox".to_string(),
        other => other.to_string(),
    }
}

/// The board's words for a task with a live run: "Running on macmini (claude-code)" or
/// "Queued for the fleet".
pub fn board_text(run: &FleetRun) -> String {
    match (run.status, &run.node_name) {
        (RunStatus::Queued, _) | (_, None) => "Queued for the fleet".to_string(),
        (_, Some(node)) => format!("Running on {node} ({})", run.harness),
    }
}

/// Why a queued run waits, from the nodes as they are (`Need::RunUnclaimed`).
pub fn unclaimed_reason(
    run: &FleetRun,
    nodes: &[FleetNode],
    vault: &VaultBindings,
    now: OffsetDateTime,
) -> String {
    let live: Vec<&FleetNode> = nodes
        .iter()
        .filter(|n| n.status != NodeStatus::Removed && run.placeable_on(n))
        .collect();
    if let Some(selector) = run.selector()
        && live.is_empty()
    {
        return format!("No node matches its selector ({selector})");
    }
    let harness = harness_name(&run.harness);
    if !live.iter().any(|n| n.online(now)) {
        return "No node is online".to_string();
    }
    let offering: Vec<&&FleetNode> = live
        .iter()
        .filter(|n| n.harnesses.iter().any(|h| h.name == run.harness))
        .collect();
    if offering.is_empty() {
        return format!("No node offers {harness}");
    }
    if offering.iter().all(|n| n.status == NodeStatus::Draining) {
        return format!("Every node that offers {harness} is draining");
    }
    let ready = |n: &FleetNode| {
        n.harnesses
            .iter()
            .any(|h| h.name == run.harness && harness_ready(n.id, h, vault))
    };
    // Kubernetes nodes cannot sign in: when only they offer it, ask for a key alone.
    let keys_only = offering.iter().all(|n| n.is_k8s());
    if !offering.iter().any(|n| ready(n)) {
        if keys_only {
            return format!(
                "{harness} needs an API key on every node that offers it: Bind an API key to \
                 it in Provider API credentials on the Fleet page"
            );
        }
        return format!("{harness} needs sign-in or an API key on every node that offers it");
    }
    if !offering.iter().any(|n| n.online(now)) {
        return format!("No node that offers {harness} is online");
    }
    // Each condition holds on some node, but maybe not all on one.
    let eligible = offering
        .iter()
        .any(|n| n.online(now) && n.status == NodeStatus::Active && ready(n));
    if !eligible {
        if keys_only {
            return format!(
                "No node that offers {harness} is online, taking runs and on an API key"
            );
        }
        return format!(
            "No node that offers {harness} is online, taking runs and signed in or on an API key"
        );
    }
    "Every node that offers it is busy".to_string()
}

// ---------------------------------------------------------------- views

pub struct HarnessView {
    pub name: String,
    pub version: String,
    pub signed_in: bool,
    /// Signed out, but a vault API key bound to it lets it take runs.
    pub on_api_key: bool,
    /// Needs sign-in here, though a vault API key for it is bound to another node.
    pub key_elsewhere: bool,
}

pub struct NodeRow {
    pub id: String,
    pub name: String,
    pub aspect: &'static str,
    pub state: String,
    pub harnesses: Vec<HarnessView>,
    /// "1 of 2 busy".
    pub capacity: String,
    pub profile: String,
    pub last_seen: Option<Stamp>,
    pub version: String,
    /// `macos aarch64`.
    pub platform: String,
    pub draining: bool,
    pub labels: Vec<String>,
    /// From the label `executor:<name>`; `local` without one.
    pub executor: String,
    /// `FleetNode::is_k8s`: its harnesses cannot sign in, only take a vault API key.
    pub k8s: bool,
}

fn node_row(now: OffsetDateTime, n: &FleetNode, vault: &VaultBindings, busy: usize) -> NodeRow {
    let online = n.online(now);
    let (aspect, state) = match (n.status, online) {
        (NodeStatus::Removed, _) => ("cancelled", "Removed".to_string()),
        (NodeStatus::Draining, true) => ("gated", "Draining".to_string()),
        (NodeStatus::Active, true) => ("live", "Online".to_string()),
        (status, false) => {
            let since = match n.last_heartbeat_at {
                Some(t) => format!("Offline since {}", Stamp::new(now, t).text),
                None => "Not connected yet".to_string(),
            };
            let draining = if status == NodeStatus::Draining {
                ", draining"
            } else {
                ""
            };
            ("stale", format!("{since}{draining}"))
        }
    };
    NodeRow {
        id: n.id.to_string(),
        name: n.name.clone(),
        aspect,
        state,
        harnesses: n
            .harnesses
            .iter()
            .map(|h| HarnessView {
                name: harness_name(&h.name).to_string(),
                version: h.version.clone(),
                signed_in: h.signed_in(),
                on_api_key: on_api_key(n.id, h, vault),
                key_elsewhere: vault.covers_elsewhere(n.id, &h.name),
            })
            .collect(),
        capacity: format!("{busy} of {} busy", n.capacity),
        profile: profile_words(&n.permission_profile),
        last_seen: n.last_heartbeat_at.map(|t| Stamp::new(now, t)),
        version: n.version.clone().unwrap_or_default(),
        platform: [n.os.as_deref(), n.arch.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" "),
        draining: n.status == NodeStatus::Draining,
        labels: n.labels.clone(),
        executor: n
            .labels
            .iter()
            .find_map(|l| l.strip_prefix("executor:"))
            .filter(|e| !e.is_empty())
            .unwrap_or("local")
            .to_string(),
        k8s: n.is_k8s(),
    }
}

/// One run as the lists show it.
pub struct RunRow {
    pub id: String,
    pub short: String,
    pub href: String,
    pub task_href: String,
    pub task_title: String,
    pub harness: String,
    pub purpose: &'static str,
    pub aspect: &'static str,
    pub state: &'static str,
    pub outcome: Option<&'static str>,
    pub node: Option<String>,
    pub queued: Stamp,
    pub ended: Option<Stamp>,
    pub live: bool,
    /// Where the run may go, in words (`FleetRun::selector`).
    pub selector: Option<String>,
    /// Why a queued run waits (the Fleet page only).
    pub waiting: Option<String>,
}

fn run_row(now: OffsetDateTime, r: &FleetRun, task_title: String) -> RunRow {
    let (aspect, state) = run_state(r.status);
    RunRow {
        id: r.id.to_string(),
        short: run_short(r.id),
        href: format!("/ui/runs/{}", r.id),
        task_href: format!("/ui/tasks/{}", r.task_id),
        task_title,
        harness: harness_name(&r.harness).to_string(),
        purpose: purpose_words(r),
        aspect,
        state,
        outcome: r.outcome.map(outcome_words),
        node: r.node_name.clone(),
        queued: Stamp::new(now, r.queued_at),
        ended: r.ended_at.map(|t| Stamp::new(now, t)),
        live: r.status.is_live(),
        selector: r.selector(),
        waiting: None,
    }
}

async fn run_rows(
    labels: &mut Labels<'_>,
    now: OffsetDateTime,
    runs: &[FleetRun],
) -> StoreResult<Vec<RunRow>> {
    let ids: Vec<TaskId> = runs.iter().map(|r| r.task_id).collect();
    labels.prefetch_titles(&ids).await?;
    let mut rows = Vec::with_capacity(runs.len());
    for r in runs {
        let title = labels.task_title(r.task_id).await?.unwrap_or_default();
        rows.push(run_row(now, r, title));
    }
    Ok(rows)
}

fn fleet_error(e: FleetError) -> UiError {
    match e {
        FleetError::NoTask => UiError::NotFound("No such task."),
        FleetError::NoRun => UiError::NotFound("No such run."),
        FleetError::Refused(m) => UiError::Conflict(m),
        other => UiError::Internal(other.to_string()),
    }
}

fn run_id(raw: &str) -> UiResult<FleetRunId> {
    raw.parse().map_err(|_| UiError::NotFound("No such run."))
}

// ---------------------------------------------------------------- Fleet page

/// The Connect a node panel: the form, or why there is none, and the issued code.
#[derive(Default)]
pub struct ConnectNode {
    /// No address to hand a node (`AXL_PUBLIC_URL` is needed): the hint replaces the form.
    pub hint: Option<String>,
    pub error: Option<String>,
    pub name: String,
    pub issued: Option<IssuedNode>,
}

pub struct IssuedNode {
    pub name: String,
    pub code: String,
    pub enroll_cmd: String,
    pub service_cmd: &'static str,
    pub expires_iso: String,
    pub left: i64,
    pub left_text: String,
}

#[derive(Template)]
#[template(path = "fleet.html")]
struct FleetPage {
    shell: Shell,
    /// No `AXL_SECRET_KEY`: runs use each machine's own GitHub credentials (owner decision Q2).
    no_secret_key: bool,
    nodes: Vec<NodeRow>,
    live: Vec<RunRow>,
    recent: Vec<RunRow>,
    connect: ConnectNode,
    /// `NODE_CLI_AVAILABLE`: offer Connect a node.
    node_cli: bool,
    vault_ready: bool,
    credentials: Vec<VaultCredentialRow>,
    bindings: Vec<VaultBindingRow>,
}

struct VaultCredentialRow {
    id: String,
    provider: String,
    version: i64,
    status: String,
    created: String,
}

struct VaultBindingRow {
    credential_id: String,
    provider: String,
    harness: String,
    node: String,
    node_id: String,
}

#[derive(Deserialize)]
pub(super) struct FleetCredentialForm {
    credential_id: Option<String>,
    provider: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    bearer_token: String,
    #[serde(default)]
    service_account_json: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    resource: String,
    #[serde(default)]
    project: String,
}

impl Drop for FleetCredentialForm {
    fn drop(&mut self) {
        use secrecy::zeroize::Zeroize;
        self.api_key.zeroize();
        self.bearer_token.zeroize();
        self.service_account_json.zeroize();
    }
}

#[derive(Deserialize)]
pub(super) struct FleetBindingForm {
    binding: String,
    node_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct FleetUnbindForm {
    credential_id: String,
    harness: String,
    node_id: Option<String>,
}

fn host_header(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::HOST).and_then(|v| v.to_str().ok())
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => format!("{}{}.", f.to_uppercase(), c.as_str().trim_end_matches('.')),
        None => String::new(),
    }
}

async fn render_fleet(
    state: &AppState,
    session: &SessionCtx,
    connect: ConnectNode,
) -> UiResult<Response> {
    let now = state.clock.now();
    let nodes = state.store.fleet_nodes().await?;
    let live = state
        .store
        .fleet_runs(&RunFilter {
            live_only: true,
            limit: LIVE_RUNS,
            ..RunFilter::default()
        })
        .await?;
    let recent = state
        .store
        .fleet_runs(&RunFilter {
            ended_only: true,
            limit: RECENT_RUNS,
            ..RunFilter::default()
        })
        .await?;
    let vault = VaultBindings::usable(&*state.store, now, state.config.secret_key.as_ref()).await?;
    let vault_ready = state.config.secret_key.is_some();
    let listing = if vault_ready {
        crate::http::fleet::service(state)
            .credential_listing()
            .await
            .map_err(|_| UiError::Internal("fleet credential listing failed".into()))?
    } else {
        crate::service::fleet_credentials::FleetCredentialListing {
            credentials: Vec::new(),
            bindings: Vec::new(),
        }
    };
    let provider_by_id: std::collections::HashMap<_, _> = listing
        .credentials
        .iter()
        .map(|c| (c.id.clone(), c.provider.clone()))
        .collect();
    let busy = |id: FleetNodeId| {
        live.iter()
            .filter(|r| r.node_id == Some(id) && r.status != RunStatus::Queued)
            .count()
    };
    let mut labels = Labels::load(&*state.store).await?;
    html(&FleetPage {
        shell: Shell::load(state, session, Nav::Fleet).await?,
        no_secret_key: state.config.secret_key.is_none(),
        nodes: nodes
            .iter()
            .filter(|n| n.status != NodeStatus::Removed)
            .map(|n| node_row(now, n, &vault, busy(n.id)))
            .collect(),
        live: {
            let mut rows = run_rows(&mut labels, now, &live).await?;
            for (row, run) in rows.iter_mut().zip(&live) {
                if run.status == RunStatus::Queued {
                    row.waiting = Some(unclaimed_reason(run, &nodes, &vault, now));
                }
            }
            rows
        },
        recent: run_rows(&mut labels, now, &recent).await?,
        connect,
        node_cli: NODE_CLI_AVAILABLE,
        vault_ready,
        credentials: listing
            .credentials
            .into_iter()
            .map(|c| VaultCredentialRow {
                id: c.id,
                provider: c.provider,
                version: c.config_version,
                status: c.status,
                created: c.created_at.to_string(),
            })
            .collect(),
        bindings: listing
            .bindings
            .into_iter()
            .map(|b| {
                let provider = provider_by_id
                    .get(&b.credential_id)
                    .cloned()
                    .unwrap_or_default();
                let node = b
                    .node_id
                    .and_then(|id| nodes.iter().find(|n| n.id == id).map(|n| n.name.clone()))
                    .unwrap_or_else(|| "Any enrolled node".into());
                VaultBindingRow {
                    credential_id: b.credential_id,
                    provider,
                    harness: b.harness,
                    node,
                    node_id: b.node_id.map(|id| id.to_string()).unwrap_or_default(),
                }
            })
            .collect(),
    })
}

/// `GET /ui/fleet`.
pub(super) async fn fleet_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
) -> UiResult<Response> {
    let connect = ConnectNode {
        hint: state
            .config
            .advertised_url(host_header(&headers))
            .err()
            .map(|e| capitalised(&e.to_string())),
        ..ConnectNode::default()
    };
    render_fleet(&state, &session, connect).await
}

/// A node name: 1 to 64 letters, digits, dots, dashes or underscores (it goes into a shell
/// command unquoted).
fn valid_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    let ok = (1..=NAME_MAX).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if ok {
        Ok(name.to_string())
    } else {
        Err(format!(
            "Name the node in 1 to {NAME_MAX} letters, digits, dots, dashes or underscores, \
             for example \"macmini\"."
        ))
    }
}

#[derive(Deserialize)]
pub struct ConnectForm {
    #[serde(default)]
    name: String,
}

/// `POST /ui/fleet/connect`: issues a node enrollment code and shows it, with the commands
/// that use it, in this response only.
pub(super) async fn connect_node(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Form(form): Form<ConnectForm>,
) -> UiResult<Response> {
    // No `axl node` in this release: a code would be useless, so none is minted.
    if !NODE_CLI_AVAILABLE {
        let mut res = render_fleet(&state, &session, ConnectNode::default()).await?;
        *res.status_mut() = axum::http::StatusCode::CONFLICT;
        return Ok(res);
    }
    let url = match state.config.advertised_url(host_header(&headers)) {
        Ok(url) => url,
        Err(e) => {
            let connect = ConnectNode {
                hint: Some(capitalised(&e.to_string())),
                ..ConnectNode::default()
            };
            return render_fleet(&state, &session, connect).await;
        }
    };
    let name = match valid_name(&form.name) {
        Ok(name) => name,
        Err(error) => {
            let connect = ConnectNode {
                error: Some(error),
                name: form.name,
                ..ConnectNode::default()
            };
            let mut res = render_fleet(&state, &session, connect).await?;
            *res.status_mut() = axum::http::StatusCode::UNPROCESSABLE_ENTITY;
            return Ok(res);
        }
    };
    let issued = state
        .enroll
        .issue_code_for(&name, EnrollmentPurpose::Node)
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let left = (issued.expires_at - state.clock.now())
        .whole_seconds()
        .max(0);
    let connect = ConnectNode {
        issued: Some(IssuedNode {
            enroll_cmd: format!(
                "axl node enroll --code {} --name {name} --server {url}",
                issued.code
            ),
            service_cmd: "axl service install --node",
            expires_iso: issued
                .expires_at
                .to_offset(time::UtcOffset::UTC)
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
            left,
            left_text: format!("expires in {}:{:02}", left / 60, left % 60),
            code: issued.code,
            name,
        }),
        ..ConnectNode::default()
    };
    let mut res = render_fleet(&state, &session, connect).await?;
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `POST /ui/fleet/nodes/{id}/{action}`: `drain`, `undrain` or `remove` (which revokes the
/// node's token).
pub(super) async fn node_action(
    State(state): State<AppState>,
    Path((id, action)): Path<(String, String)>,
) -> UiResult<Response> {
    let id: FleetNodeId = id.parse().map_err(|_| UiError::NotFound("No such node."))?;
    let (status, drain) = match action.as_str() {
        "drain" => (NodeStatus::Draining, Some(true)),
        "undrain" => (NodeStatus::Active, Some(false)),
        "remove" => (NodeStatus::Removed, None),
        _ => return Err(UiError::NotFound("No such action.")),
    };
    if !state
        .store
        .fleet_set_node_status(id, status, state.clock.now())
        .await?
    {
        return Err(UiError::Conflict(
            "That node is no longer enrolled.".to_string(),
        ));
    }
    if drain.is_some() {
        state
            .bus
            .emit(Event::FleetHint {
                fleet_hint: "node_drain".to_string(),
                node: Some(id),
                run: None,
                task: None,
                drain,
            })
            .await;
    }
    Ok(see_other("/ui/fleet"))
}

pub(super) async fn put_fleet_credential(
    State(state): State<AppState>,
    Form(mut form): Form<FleetCredentialForm>,
) -> UiResult<Response> {
    let credential_id = form.credential_id.as_deref().filter(|id| !id.is_empty());
    let service = crate::http::fleet::service(&state);
    let provider = if let Some(id) = credential_id {
        service
            .credential_listing()
            .await
            .map_err(|_| UiError::Conflict("Could not load this Fleet credential.".into()))?
            .credentials
            .into_iter()
            .find(|credential| credential.id == id)
            .map(|credential| credential.provider)
            .ok_or(UiError::Conflict(
                "That Fleet credential is no longer available.".into(),
            ))?
    } else {
        form.provider.clone()
    };
    let (secret_name, secret) = match provider.as_str() {
        "amazon-bedrock" => ("bearer_token", std::mem::take(&mut form.bearer_token)),
        "google-vertex" => (
            "service_account_json",
            std::mem::take(&mut form.service_account_json),
        ),
        _ => ("api_key", std::mem::take(&mut form.api_key)),
    };
    let secrets = Value::Object(serde_json::Map::from_iter([(
        secret_name.into(),
        Value::String(secret),
    )]));
    let config = match provider.as_str() {
        "amazon-bedrock" => serde_json::json!({ "region": form.region }),
        "azure" => serde_json::json!({ "resource": form.resource }),
        "google-vertex" => {
            serde_json::json!({ "project": form.project, "region": form.region })
        }
        _ => serde_json::json!({}),
    };
    service
        .put_api_key(credential_id, &provider, secrets, config, state.clock.now())
        .await
        .map_err(|_| UiError::Conflict("Could not save this Fleet credential.".into()))?;
    Ok(see_other("/ui/fleet#fleet-credentials"))
}

pub(super) async fn bind_fleet_credential(
    State(state): State<AppState>,
    Form(form): Form<FleetBindingForm>,
) -> UiResult<Response> {
    let (credential_id, harness) = form.binding.split_once('|').ok_or(UiError::BadRequest(
        "Choose a supported credential binding.",
    ))?;
    let node_id = form
        .node_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(|id| id.parse::<FleetNodeId>())
        .transpose()
        .map_err(|_| UiError::Invalid("Choose an enrolled node.".into()))?;
    if !crate::http::fleet::service(&state)
        .bind_api_key(credential_id, harness, node_id)
        .await
        .map_err(|_| UiError::Conflict("That credential cannot be bound to this harness.".into()))?
    {
        return Err(UiError::Conflict(
            "That credential is no longer available.".into(),
        ));
    }
    Ok(see_other("/ui/fleet#fleet-credentials"))
}

pub(super) async fn unbind_fleet_credential(
    State(state): State<AppState>,
    Form(form): Form<FleetUnbindForm>,
) -> UiResult<Response> {
    let node_id = form
        .node_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(|id| id.parse::<FleetNodeId>())
        .transpose()
        .map_err(|_| UiError::Invalid("Choose an enrolled node.".into()))?;
    if !crate::http::fleet::service(&state)
        .unbind_api_key(&form.credential_id, &form.harness, node_id)
        .await
        .map_err(|_| UiError::Conflict("That credential binding could not be removed.".into()))?
    {
        return Err(UiError::Conflict(
            "That credential binding no longer exists.".into(),
        ));
    }
    Ok(see_other("/ui/fleet#fleet-credentials"))
}

fn see_other(to: &str) -> Response {
    (
        axum::http::StatusCode::SEE_OTHER,
        [(header::LOCATION, to.to_string())],
    )
        .into_response()
}

// ---------------------------------------------------------------- run page

pub struct EventLine {
    pub at: Stamp,
    pub kind: String,
    pub detail: String,
}

pub struct LogLine {
    pub at: Stamp,
    pub stream: String,
    pub text: String,
}

/// The run page's facts beyond its row.
pub struct RunDetail {
    pub slot: Option<u32>,
    pub attempt: u32,
    pub retry_of: Option<(String, String)>,
    pub requested_by: String,
    pub reason: String,
    pub claimed: Option<Stamp>,
    pub started: Option<Stamp>,
    pub deadline: Option<Stamp>,
    pub max_runtime_minutes: u32,
    pub exit_code: Option<i32>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    /// The task's current PR: its link and number.
    pub pr: Option<(String, i64)>,
    /// Harness-written.
    pub summary: Option<String>,
    pub error: Option<String>,
    pub tail: Option<String>,
    pub log_bytes: i64,
}

#[derive(Template)]
#[template(path = "run.html")]
struct RunPage {
    shell: Shell,
    run: RunRow,
    detail: RunDetail,
    events: Vec<EventLine>,
    /// `node` and `stderr` lines.
    log: Vec<LogLine>,
    /// `stdout` lines (the harness's JSON), folded behind "Show raw output".
    raw: Vec<LogLine>,
    /// The page shows the first `LOG_LINES` lines only.
    log_cut: bool,
    /// Refresh every 5 s: the run is live, or it ended (within `SETTLE_POLL`) and its outcome
    /// is not recorded yet.
    poll: bool,
}

/// An event kind in words: `log_capped` → "Log capped".
fn event_words(kind: &str) -> String {
    capitalised(&kind.replace('_', " "))
        .trim_end_matches('.')
        .to_string()
}

/// `GET /ui/runs/{id}`.
pub(super) async fn run_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let id = run_id(&id)?;
    let run = state
        .store
        .fleet_run(id)
        .await?
        .ok_or(UiError::NotFound("No such run."))?;
    let now = state.clock.now();
    let mut labels = Labels::load(&*state.store).await?;
    let title = labels.task_title(run.task_id).await?.unwrap_or_default();
    let events = state
        .store
        .fleet_run_events(id)
        .await?
        .into_iter()
        .map(|e| EventLine {
            at: Stamp::new(now, e.at),
            kind: event_words(&e.kind),
            detail: match &e.detail {
                serde_json::Value::Object(m) if m.is_empty() => String::new(),
                serde_json::Value::Null => String::new(),
                d => d.to_string(),
            },
        })
        .collect();
    let lines = state.store.fleet_run_logs(id, 0, LOG_LINES).await?;
    let log_cut = lines.len() as u32 >= LOG_LINES;
    let (raw, log): (Vec<_>, Vec<_>) = lines
        .into_iter()
        .map(|l| LogLine {
            at: Stamp::new(now, l.at),
            stream: l.stream,
            text: l.text,
        })
        .partition(|l| l.stream == "stdout");
    let stack = state.store.task_prs(&[run.task_id]).await?;
    let pr = crate::store::current_pr(&stack).and_then(|p| Some((p.url.clone(), p.number?)));
    let detail = RunDetail {
        slot: run.slot,
        attempt: run.attempt,
        retry_of: run
            .retry_of
            .map(|r| (format!("/ui/runs/{r}"), run_short(r))),
        requested_by: run.requested_by.clone(),
        reason: run.reason.clone(),
        claimed: run.claimed_at.map(|t| Stamp::new(now, t)),
        started: run.started_at.map(|t| Stamp::new(now, t)),
        deadline: run.deadline_at.map(|t| Stamp::new(now, t)),
        max_runtime_minutes: run.max_runtime_minutes,
        exit_code: run.exit_code,
        branch: run.branch.clone(),
        head_sha: run.head_sha.clone(),
        pr,
        summary: run.summary.clone(),
        error: run.error.clone(),
        tail: run.log_tail.clone(),
        log_bytes: run.log_bytes,
    };
    html(&RunPage {
        shell: Shell::load(&state, &session, Nav::Fleet).await?,
        run: run_row(now, &run, title),
        detail,
        events,
        log,
        raw,
        log_cut,
        poll: run.status.is_live()
            || (run.outcome.is_none() && run.ended_at.is_none_or(|t| now - t < SETTLE_POLL)),
    })
}

#[derive(Deserialize)]
pub struct BackForm {
    #[serde(default)]
    back: String,
}

/// Where an action returns: the Needs you page that sent it, a UI page it names, or `default`.
fn back_or(back: &str, default: &str) -> String {
    if let Some(to) = super::actions::needs_return(back) {
        return to;
    }
    // Only a path of this UI, never another origin (`//host`).
    if back.starts_with("/ui/") && !back.contains("//") {
        return back.to_string();
    }
    default.to_string()
}

/// `POST /ui/runs/{id}/cancel`: the human's **Cancel run**.
pub(super) async fn cancel_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BackForm>,
) -> UiResult<Response> {
    let id = run_id(&id)?;
    let fleet = crate::http::fleet::service(&state);
    fleet.cancel_run(id, BY_HUMAN).await.map_err(fleet_error)?;
    Ok(see_other(&back_or(&form.back, &format!("/ui/runs/{id}"))))
}

/// `POST /ui/runs/{id}/retry`: queues the run's task on the fleet again, on the same harness
/// and selector.
pub(super) async fn retry_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BackForm>,
) -> UiResult<Response> {
    let id = run_id(&id)?;
    let run = state
        .store
        .fleet_run(id)
        .await?
        .ok_or(UiError::NotFound("No such run."))?;
    if run.status.is_live() {
        return Err(UiError::Conflict(
            "This run is still live: cancel it first.".to_string(),
        ));
    }
    let fleet = crate::http::fleet::service(&state);
    let placement = crate::service::fleet::Placement {
        node: run.require_node.clone(),
        labels: run.require_labels.clone(),
        exact: true,
    };
    let queued = fleet
        .request_run_placed(run.task_id, Some(&run.harness), placement, BY_HUMAN)
        .await
        .map_err(fleet_error)?;
    Ok(see_other(&back_or(
        &form.back,
        &format!("/ui/runs/{}", queued.id),
    )))
}

// ---------------------------------------------------------------- task page

pub struct HarnessOption {
    pub value: &'static str,
    pub label: &'static str,
    pub selected: bool,
    /// Some node that is not removed offers it.
    pub offered: bool,
}

/// The task page's Fleet panel.
pub struct TaskFleetPanel {
    pub task: String,
    pub runs: Vec<RunRow>,
    pub harnesses: Vec<HarnessOption>,
    /// "Run on fleet", or "Run follow-up" when an ended run holds the task.
    pub verb: &'static str,
    /// Why the button is off, in words.
    pub refusal: Option<String>,
    /// The project's `fleet.node` and `fleet.labels`, the fields' placeholders.
    pub node_default: String,
    pub labels_default: String,
}

/// The Fleet panel for `task`; `None` when no node is enrolled and the task never ran.
pub(super) async fn task_panel(
    state: &AppState,
    labels: &mut Labels<'_>,
    task: &Task,
) -> StoreResult<Option<TaskFleetPanel>> {
    let now = state.clock.now();
    let runs = state
        .store
        .fleet_runs(&RunFilter {
            task: Some(task.id),
            limit: TASK_RUNS,
            ..RunFilter::default()
        })
        .await?;
    let nodes: Vec<FleetNode> = state
        .store
        .fleet_nodes()
        .await?
        .into_iter()
        .filter(|n| n.status != NodeStatus::Removed)
        .collect();
    if nodes.is_empty() && runs.is_empty() {
        return Ok(None);
    }
    let github = state
        .store
        .get_project(task.project_id)
        .await?
        .is_some_and(|p| crate::shared::links::is_github_key(&p.key));
    let settings =
        crate::service::settings::effective(&*state.store, Some(task.project_id)).await?;
    let default = settings.fleet_default_harness();
    let offered = |h: &str| {
        nodes
            .iter()
            .any(|n| n.harnesses.iter().any(|o| o.name == h))
    };
    let pick = if offered(&default) {
        Some(default.as_str())
    } else {
        HARNESSES.iter().copied().find(|h| offered(h))
    };
    let held_by_ended_run = task.owner_session_id.is_some()
        && runs
            .iter()
            .any(|r| !r.status.is_live() && r.session_id == task.owner_session_id);
    let held = matches!(
        task.status,
        TaskStatus::Claimed
            | TaskStatus::Planning
            | TaskStatus::Blocked
            | TaskStatus::Review
            | TaskStatus::Delivering
    );
    let lapsed = matches!(task.status, TaskStatus::Claimed | TaskStatus::Planning)
        && task.lease_expires_at.is_some_and(|t| t < now);
    let live = runs.iter().find(|r| r.status.is_live());
    let refusal = if !github {
        Some(
            "Local projects cannot run on a fleet: a node clones the repository from GitHub."
                .to_string(),
        )
    } else if let Some(r) = live {
        Some(match (&r.node_name, r.status) {
            (Some(node), s) if s != RunStatus::Queued => format!("Already running on {node}."),
            _ => "Already queued for the fleet.".to_string(),
        })
    } else if !(task.status == TaskStatus::Open || lapsed || (held && held_by_ended_run)) {
        Some(if held {
            "An agent holds this task: it runs on the fleet once released.".to_string()
        } else {
            format!("A {} task does not run on the fleet.", task.status.as_str())
        })
    } else if pick.is_none() && nodes.is_empty() && !NODE_CLI_AVAILABLE {
        Some(
            "No node can be connected yet: connecting one needs the axl node command, which \
             arrives in a later release."
                .to_string(),
        )
    } else if pick.is_none() {
        Some(format!(
            "No node offers {}: connect one on the Fleet page.",
            HARNESSES
                .iter()
                .map(|h| harness_name(h))
                .collect::<Vec<_>>()
                .join(" or ")
        ))
    } else {
        None
    };
    Ok(Some(TaskFleetPanel {
        task: task.id.to_string(),
        runs: run_rows(labels, now, &runs).await?,
        harnesses: HARNESSES
            .iter()
            .map(|h| HarnessOption {
                value: h,
                label: harness_name(h),
                selected: Some(*h) == pick,
                offered: offered(h),
            })
            .collect(),
        verb: if held_by_ended_run {
            "Run follow-up"
        } else {
            "Run on fleet"
        },
        refusal,
        node_default: settings.fleet_node().unwrap_or_else(|| "any node".into()),
        labels_default: match settings.fleet_labels() {
            l if l.is_empty() => "any labels".into(),
            l => l.join(", "),
        },
    }))
}

#[derive(Deserialize)]
pub struct RunForm {
    #[serde(default)]
    harness: String,
    /// Blank: the project's `fleet.node`.
    #[serde(default)]
    node: String,
    /// Comma or space separated; blank: the project's `fleet.labels`.
    #[serde(default)]
    labels: String,
}

/// `POST /ui/tasks/{id}/fleet`: **Run on fleet**; opens the queued run's page.
pub(super) async fn run_on_fleet(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<RunForm>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let harness = Some(form.harness.trim()).filter(|h| !h.is_empty());
    let placement = crate::service::fleet::Placement {
        node: Some(form.node.trim().to_string()).filter(|n| !n.is_empty()),
        labels: super::settings::split_labels(&form.labels),
        exact: false,
    };
    let fleet = crate::http::fleet::service(&state);
    let run = fleet
        .request_run_placed(id, harness, placement, BY_HUMAN)
        .await
        .map_err(fleet_error)?;
    Ok(see_other(&format!("/ui/runs/{}", run.id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_names_go_into_a_command_unquoted() {
        assert_eq!(valid_name(" macmini ").unwrap(), "macmini");
        assert!(valid_name("build-01.lan_a").is_ok());
        for bad in ["", "mac mini", "a;rm", "$(x)", &"a".repeat(65)] {
            assert!(valid_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_queued_run_waits_for_one_node_that_is_online_undrained_and_ready() {
        use crate::domain::TokenId;
        use crate::store::{HarnessOffer, RunPurpose};
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let node = |name: &str, online: bool, login: &str| FleetNode {
            id: FleetNodeId::new(),
            name: name.into(),
            token_id: TokenId::new(),
            status: NodeStatus::Active,
            capacity: 1,
            labels: Vec::new(),
            harnesses: vec![HarnessOffer {
                name: "codex".into(),
                version: "0.180.0".into(),
                login: login.into(),
                account_ref: None,
            }],
            permission_profile: "sandboxed".into(),
            os: None,
            arch: None,
            version: None,
            last_heartbeat_at: Some(if online {
                now
            } else {
                now - time::Duration::hours(1)
            }),
            created_at: now,
            removed_at: None,
        };
        let run = FleetRun {
            id: FleetRunId::new(),
            task_id: TaskId::new(),
            project_id: crate::domain::ProjectId::new(),
            node_id: None,
            node_name: None,
            slot: None,
            session_id: None,
            harness: "codex".into(),
            purpose: RunPurpose::Work,
            status: RunStatus::Queued,
            outcome: None,
            attempt: 1,
            retry_of: None,
            requested_by: "human".into(),
            reason: "manual".into(),
            max_runtime_minutes: 60,
            max_retries: 1,
            lease_expires_at: None,
            lease_epoch: 0,
            deadline_at: None,
            queued_at: now,
            claimed_at: None,
            started_at: None,
            ended_at: None,
            exit_code: None,
            branch: None,
            head_sha: None,
            summary: None,
            error: None,
            log_tail: None,
            run_token_id: None,
            log_bytes: 0,
            require_node: None,
            require_labels: Vec::new(),
        };
        let none = VaultBindings::default();
        // Online but signed out, and signed in but offline: no node can take it.
        let split = [node("a", true, "needs_login"), node("b", false, "ok")];
        assert_eq!(
            unclaimed_reason(&run, &split, &none, now),
            "No node that offers Codex is online, taking runs and signed in or on an API key"
        );
        let ready = [node("a", true, "ok")];
        assert_eq!(
            unclaimed_reason(&run, &ready, &none, now),
            "Every node that offers it is busy"
        );
        // Signed out everywhere: it waits for a sign-in, unless a vault key covers the node.
        let signed_out = [node("a", true, "needs_login")];
        assert_eq!(
            unclaimed_reason(&run, &signed_out, &none, now),
            "Codex needs sign-in or an API key on every node that offers it"
        );
        let other = VaultBindings(vec![(Some(FleetNodeId::new()), "codex".into())]);
        assert_eq!(
            unclaimed_reason(&run, &signed_out, &other, now),
            "Codex needs sign-in or an API key on every node that offers it"
        );
        let keyed = VaultBindings(vec![(Some(signed_out[0].id), "codex".into())]);
        assert_eq!(
            unclaimed_reason(&run, &signed_out, &keyed, now),
            "Every node that offers it is busy"
        );
        let anywhere = VaultBindings(vec![(None, "codex".into())]);
        assert_eq!(
            unclaimed_reason(&run, &signed_out, &anywhere, now),
            "Every node that offers it is busy"
        );
        // Only Kubernetes nodes offer it: they cannot sign in, so it asks for a key.
        let k8s = |online: bool| FleetNode {
            labels: vec!["executor:k8s".into()],
            ..node("k", online, "needs_login")
        };
        assert_eq!(
            unclaimed_reason(&run, &[k8s(true)], &none, now),
            "Codex needs an API key on every node that offers it: Bind an API key to it in \
             Provider API credentials on the Fleet page"
        );
        assert_eq!(
            unclaimed_reason(&run, &[k8s(true), k8s(false)], &none, now),
            unclaimed_reason(&run, &[k8s(true)], &none, now)
        );
        let keyed_offline = VaultBindings(vec![(None, "codex".into())]);
        assert_eq!(
            unclaimed_reason(
                &run,
                &[
                    FleetNode {
                        status: NodeStatus::Draining,
                        ..k8s(true)
                    },
                    k8s(false)
                ],
                &keyed_offline,
                now
            ),
            "No node that offers Codex is online, taking runs and on an API key"
        );
        assert_eq!(
            unclaimed_reason(&run, &[k8s(true), split[0].clone()], &none, now),
            "Codex needs sign-in or an API key on every node that offers it"
        );
        let picky = FleetRun {
            require_labels: vec!["executor:docker".into()],
            ..run
        };
        assert_eq!(
            unclaimed_reason(&picky, &ready, &none, now),
            "No node matches its selector (labels executor:docker)"
        );
    }

    #[test]
    fn back_stays_inside_the_ui() {
        assert_eq!(back_or("/ui/tasks/x", "/d"), "/ui/tasks/x");
        assert_eq!(back_or("https://evil", "/d"), "/d");
        assert_eq!(back_or("/ui//evil", "/d"), "/d");
        assert_eq!(back_or("", "/d"), "/d");
    }
}
