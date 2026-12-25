//! Owner-facing registry subscriptions and per-project extension approvals.
use askama::Template;
use axum::{
    Extension,
    extract::{Form, State},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use sha2::Digest as _;
use uuid::Uuid;

use super::{
    SessionCtx,
    components::{Cell, Column, DataTable},
    views::{UiError, UiResult},
};
use crate::http::{AppState, registry_admin};
use crate::store::{
    ConfigSnapshotWrite, ExtensionApprovalWrite, ExtensionAuditWrite, ExtensionConfigReviewWrite,
    PendingChange, RegistryConfigReviewWrite,
};

#[derive(Debug)]
pub(super) struct PermissionDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged: Vec<String>,
}
#[derive(Debug)]
pub(super) struct ExtensionRow {
    pub name: String,
    pub kind: String,
    /// A `skill-source` entry's `repo @ rev` (and path), what enabling subscribes to.
    pub skill_source: Option<String>,
    pub checksum: String,
    pub content: Option<String>,
    pub pack_review: Option<crate::service::registry::packs::PackReview>,
    pub pack_error: Option<String>,
    pub version: String,
    pub description: String,
    pub permissions: Vec<String>,
    pub permission_diff: Option<PermissionDiff>,
    pub approved: bool,
    pub update_available: bool,
    pub enabled: bool,
    pub checksum_changed: bool,
    /// A proxied `mcp-tool` whose tool list changed, or an `event-sink` switched off by
    /// failed deliveries: only a new approval resumes it.
    pub stopped: bool,
    /// Why it stopped, in words.
    pub stopped_reason: String,
    /// An `event-sink`'s event types, in words; empty for other kinds.
    pub events: Vec<String>,
    /// The host an `event-sink` sends to.
    pub sink_host: String,
    /// An approved `event-sink`'s delivery state, in words.
    pub sink_status: Option<String>,
    pub next_state: String,
}
#[derive(Debug)]
pub(super) struct RegistryRow {
    pub id: String,
    pub repo: String,
    pub origin: String,
    /// `official` (the official marketplace's repository) or `untrusted`.
    pub trust: &'static str,
    pub state: String,
    pub commit: String,
    pub entries: Vec<ExtensionRow>,
}
#[derive(Debug)]
pub(super) struct PendingRow {
    pub id: String,
    pub kind: String,
    pub subject: String,
    pub from: String,
    pub to: String,
    pub permissions: Vec<String>,
    /// [`reviewed_entries`] when the page was rendered; approval refuses a change since.
    pub reviewed: String,
    /// The live repo-local rules an extension change moves, with their text.
    pub rules: Vec<super::settings::RuleChange>,
}

#[derive(Template)]
#[template(path = "registry.html")]
struct RegistrySection {
    csrf: String,
    rows: Vec<RegistryRow>,
    /// The project's repo-local rules, read-only.
    local_rules: DataTable,
    audit: DataTable,
    pending: Vec<PendingRow>,
    from: String,
    no_project: bool,
    project: String,
}

fn permission_words(s: &str) -> String {
    match s {
        "pr.read_meta" => "Read pull request titles, labels and status".into(),
        "pr.read_files" => "Read files in pull requests".into(),
        "pr.read_diff" => "Read pull request changes".into(),
        "pr.comment" => "Post comments on pull requests".into(),
        "pr.label" => "Add and remove pull request labels".into(),
        "task.note" => "Add notes to Axle tasks".into(),
        "remote.action" => "Send the pull request to an approved remote action, signed".into(),
        x if x.starts_with("net:") => format!("Connect to {} over HTTPS", &x[4..]),
        _ => format!("Additional permission: {s}"),
    }
}

fn event_words(t: &str) -> String {
    match t {
        "task.changed" => "Task status changes: task id, status and kind of change".into(),
        "request.created" => "New work requests: task id and state".into(),
        "request.decided" => "Work request decisions: task id and approved or declined".into(),
        "message.created" => "New messages: message id and recipient kind, never the text".into(),
        "delivery.health_changed" => "This project's GitHub delivery health: the state".into(),
        "settings.changed" => "This project's setting changes: the key, never the value".into(),
        _ => format!("Event {t}"),
    }
}

/// An approved sink's delivery line: always a text label, never a colour alone.
fn sink_status(row: Option<&crate::store::EventSink>) -> String {
    let at = |t: time::OffsetDateTime| {
        t.format(time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_default()
    };
    match row {
        None => "Waiting for the next event".into(),
        Some(r) if r.failures > 0 => format!(
            "Retrying after {} failed deliveries ({}), next attempt {}",
            r.failures,
            r.last_error.as_deref().unwrap_or("error"),
            r.next_attempt_at.map(at).unwrap_or_else(|| "now".into())
        ),
        Some(r) => match r.last_delivered_at {
            Some(t) => format!("Delivering; last event sent {}", at(t)),
            None => "Delivering; nothing sent yet".into(),
        },
    }
}

fn diff(current: &[String], old: &[String]) -> PermissionDiff {
    PermissionDiff {
        added: current
            .iter()
            .filter(|p| !old.contains(p))
            .map(|p| permission_words(p))
            .collect(),
        removed: old
            .iter()
            .filter(|p| !current.contains(p))
            .map(|p| permission_words(p))
            .collect(),
        unchanged: current
            .iter()
            .filter(|p| old.contains(p))
            .map(|p| permission_words(p))
            .collect(),
    }
}

/// The Registry tab's third-party section, rendered for the engine page.
pub(super) async fn section(state: &AppState, session: &SessionCtx, q: Filter) -> UiResult<String> {
    let service = registry_admin::service(state);
    let registries = service
        .list()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let pending_registries = registries.clone();
    let project_id = session.scope.map(|p| p.as_uuid());
    let approvals = if let Some(id) = project_id {
        state.store.extension_approvals(id).await?
    } else {
        vec![]
    };
    let sinks: Vec<_> = match project_id {
        Some(id) => state
            .store
            .event_sinks()
            .await?
            .into_iter()
            .filter(|s| s.project_id == id)
            .collect(),
        None => vec![],
    };
    let official = crate::service::sources::official_repo(&*state.store).await;
    let filter = q.from.unwrap_or_default();
    let mut rows = vec![];
    let mut settings = None;
    for r in registries {
        let origin = r.repo.clone();
        if !filter.is_empty() && !origin.to_lowercase().contains(&filter.to_lowercase()) {
            continue;
        }
        let mut entries = vec![];
        for e in r.entries {
            let prior_approval = approvals
                .iter()
                .filter(|a| a.registry_id == r.id && a.name == e.name)
                .max_by_key(|a| a.updated_at);
            let current_approval = approvals.iter().find(|a| {
                a.registry_id == r.id
                    && a.name == e.name
                    && a.version == e.version
                    && a.checksum == e.checksum
            });
            let current = e.permissions.clone();
            let old_permissions = prior_approval
                .and_then(|a| a.permissions.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let changed =
                prior_approval.is_some_and(|a| a.permissions != serde_json::json!(current));
            let update_available = prior_approval.is_some() && current_approval.is_none();
            let mut pack_review = None;
            let mut pack_error = None;
            if let Some(project) = session.scope
                && e.has_settings()
                && r.state == "active"
                && !(e.kind == "tier-preset" && current_approval.is_some_and(|a| a.mode == "live"))
            {
                let effective = match &settings {
                    Some(effective) => effective,
                    None => settings.insert(
                        crate::service::settings::effective_with_presets(
                            &*state.store,
                            Some(project),
                        )
                        .await?,
                    ),
                };
                match service.preview_pack(project, r.id, &e, effective).await {
                    Ok(review) => pack_review = Some(review),
                    Err(error) => pack_error = Some(error.to_string()),
                }
            }
            let is_sink = e.kind == "event-sink";
            let sink_row = sinks
                .iter()
                .find(|s| s.registry_id == r.id && s.name == e.name);
            let stopped = current_approval.is_some_and(|a| a.state == "stopped");
            entries.push(ExtensionRow {
                stopped,
                stopped_reason: if is_sink {
                    format!(
                        "Stopped after {} failed deliveries in a row{}. Approve it again to resume from the first event not delivered.",
                        crate::service::event_sinks::MAX_FAILURES,
                        sink_row
                            .and_then(|s| s.last_error.as_deref())
                            .map(|e| format!(" (last error: {e})"))
                            .unwrap_or_default()
                    )
                } else {
                    "Stopped: the extension's tool list changed since it was approved. Approve it again to serve the new tools.".into()
                },
                events: if is_sink {
                    e.fields
                        .get("events")
                        .and_then(|v| v.as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(event_words))
                        .collect()
                } else {
                    vec![]
                },
                sink_host: e
                    .source
                    .as_deref()
                    .and_then(|u| reqwest::Url::parse(u).ok())
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .unwrap_or_default(),
                sink_status: (is_sink
                    && current_approval.is_some_and(|a| a.state == "enabled"))
                .then(|| sink_status(sink_row)),
                content: e.pack_text().map(str::to_owned),
                skill_source: e.skill_source_line(),
                kind: e.kind,
                checksum: e.checksum.clone(),
                pack_review,
                pack_error,
                name: e.name,
                version: e.version,
                description: e.description,
                permissions: current.iter().map(|p| permission_words(p)).collect(),
                permission_diff: if changed {
                    Some(diff(&current, &old_permissions))
                } else {
                    None
                },
                approved: current_approval.is_some(),
                update_available,
                enabled: current_approval.is_some_and(|a| a.state == "enabled"),
                checksum_changed: prior_approval.is_some_and(|a| a.checksum != e.checksum),
                next_state: if current_approval.is_some_and(|a| a.state == "enabled") {
                    "enabled".into()
                } else {
                    "disabled".into()
                },
            });
        }
        rows.push(RegistryRow {
            id: r.id.to_string(),
            trust: if crate::service::sources::is_official(&r.repo, official.as_deref()) {
                "official"
            } else {
                "untrusted"
            },
            repo: r.repo,
            origin,
            state: r.state,
            commit: r.commit.unwrap_or_else(|| "not read".into()),
            entries,
        });
    }
    let audit = service
        .list_audit(100)
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?
        .into_iter()
        .fold(
            DataTable::new(
                "Registry audit history",
                vec![
                    Column::text("When"),
                    Column::text("Action"),
                    Column::text("Item"),
                    Column::text("By"),
                    Column::text("Result"),
                ],
                "No registry actions recorded.",
            ),
            |table, a| {
                table.row(vec![
                    Cell::new(
                        a.created_at
                            .format(&time::format_description::well_known::Rfc3339)
                            .unwrap_or_default(),
                    ),
                    Cell::new(a.action),
                    Cell::new(
                        a.extension_name
                            .or_else(|| a.registry_id.map(|id| id.to_string()))
                            .unwrap_or_else(|| "Registry".into()),
                    ),
                    Cell::new(a.actor.unwrap_or_else(|| "system".into())),
                    Cell::new(a.outcome.unwrap_or_default()),
                ])
            },
        );
    let open = state.store.open_pending_changes().await?;
    let mut local_rules = DataTable::new(
        "Repo-local rules",
        vec![
            Column::text("Rule"),
            Column::text("State"),
            Column::text("Mode"),
            Column::text("Pending change"),
        ],
        "This project's config file declares no repo-local rules.",
    );
    if let Some(project) = session.scope {
        use crate::service::registry::rules::{local_live, repo_file};
        // A folded project's file is its survivor's (`project_rules`).
        let project = state
            .store
            .get_project(project)
            .await?
            .map_or(project, |p| p.id);
        let subject = format!("{project}/extensions");
        let pending = open
            .iter()
            .find(|c| c.kind == "extension_enable" && c.subject == subject)
            .map(|c| c.id.to_string());
        if let Some(parsed) = repo_file(&*state.store, project).await? {
            let enabled = &parsed["extensions"]["enable"];
            for r in parsed["local_rules"].as_array().into_iter().flatten() {
                let name = r["name"].as_str().unwrap_or_default();
                let on = enabled
                    .as_array()
                    .is_some_and(|a| a.iter().any(|n| n.as_str() == Some(name)));
                local_rules = local_rules.row(vec![
                    Cell::new(name),
                    Cell::new(if on { "enabled" } else { "not enabled" }),
                    Cell::new(match (on, local_live(&parsed, r)) {
                        (false, _) => "does not run",
                        (true, true) => "live: acts",
                        (true, false) => "shadow: records only",
                    }),
                    match &pending {
                        Some(id) => Cell::link("Review the open change", format!("#pending-{id}")),
                        None => Cell::new("none"),
                    },
                ]);
            }
        }
    }
    // The applied repo files hold the rules' text; read (cached) only for an extension change.
    let live = if open.iter().any(|c| c.kind == "extension_enable") {
        state.store.live_config_snapshots().await?
    } else {
        Vec::new()
    };
    let pending = open
        .into_iter()
        .filter(is_registry_config_change)
        .map(|change| pending_row(change, &pending_registries, &live))
        .collect();
    Ok(RegistrySection {
        csrf: session.csrf.clone(),
        rows,
        local_rules,
        audit,
        pending,
        from: filter,
        no_project: project_id.is_none(),
        project: project_id.map(|id| id.to_string()).unwrap_or_default(),
    }
    .render()?)
}

#[derive(Deserialize, Default)]
pub(super) struct Filter {
    from: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct RepoForm {
    repo: String,
}
#[derive(Deserialize)]
pub(super) struct RegistryForm {
    id: Uuid,
}
#[derive(Deserialize)]
pub(super) struct EntryForm {
    registry_id: Uuid,
    name: String,
    version: String,
    mode: Option<String>,
    project: Option<Uuid>,
    checksum: Option<String>,
    pack_review: Option<String>,
    confirm_gated: Option<bool>,
}
#[derive(Deserialize)]
pub(super) struct EntrySwitchForm {
    registry_id: Uuid,
    name: String,
    version: String,
    state: String,
}
#[derive(Deserialize)]
pub(super) struct PendingForm {
    id: Uuid,
    decision: String,
    #[serde(default)]
    reviewed: String,
}

pub(super) async fn add(
    State(state): State<AppState>,
    Form(f): Form<RepoForm>,
) -> UiResult<Response> {
    registry_admin::service(&state)
        .add(&f.repo, "owner")
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    Ok(Redirect::to("/ui/engine/registry").into_response())
}
pub(super) async fn refresh(
    State(state): State<AppState>,
    Form(f): Form<RegistryForm>,
) -> UiResult<Response> {
    let service = registry_admin::service(&state);
    let list = service
        .list()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let r = list
        .iter()
        .find(|r| r.id == f.id)
        .ok_or(UiError::NotFound("registry"))?;
    service
        .refresh(&r.repo, "owner")
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    Ok(Redirect::to("/ui/engine/registry").into_response())
}
pub(super) async fn registry_switch(
    State(state): State<AppState>,
    Form(f): Form<RegistryForm>,
) -> UiResult<Response> {
    let service = registry_admin::service(&state);
    let list = service
        .list()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let r = list
        .iter()
        .find(|r| r.id == f.id)
        .ok_or(UiError::NotFound("registry"))?;
    let spec = r.repo.clone();
    if r.state == "disabled" {
        service.enable(&spec, "owner").await
    } else {
        service.disable(&spec, "owner").await
    }
    .map_err(|e| UiError::Invalid(e.to_string()))?;
    Ok(Redirect::to("/ui/engine/registry").into_response())
}
pub(super) async fn approve(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Form(f): Form<EntryForm>,
) -> UiResult<Response> {
    let project = session.scope.ok_or(UiError::BadRequest(
        "Choose a project scope to approve an extension.",
    ))?;
    let service = registry_admin::service(&state);
    let list = service
        .list()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let r = list
        .iter()
        .find(|r| r.id == f.registry_id)
        .ok_or(UiError::NotFound("registry"))?;
    let e = r
        .entries
        .iter()
        .find(|e| e.name == f.name && e.version == f.version)
        .ok_or(UiError::NotFound("extension"))?;
    if e.is_pack()
        && (f.project != Some(project.as_uuid()) || f.checksum.as_deref() != Some(&e.checksum))
    {
        return Err(UiError::Conflict(
            "The selected project or pack changed. Review it again.".into(),
        ));
    }
    if let Some(reviewed) = f.pack_review {
        service
            .apply_pack(
                project,
                r.id,
                e,
                &reviewed,
                f.confirm_gated.unwrap_or(false),
            )
            .await
            .map_err(|e| UiError::Invalid(e.to_string()))?;
        return Ok(Redirect::to("/ui/engine/registry").into_response());
    }
    service
        .approve(
            project.as_uuid(),
            r.id,
            e,
            f.mode.as_deref().unwrap_or("shadow"),
            "owner",
        )
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    Ok(Redirect::to("/ui/engine/registry").into_response())
}
pub(super) async fn extension_switch(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Form(f): Form<EntrySwitchForm>,
) -> UiResult<Response> {
    let project = session.scope.ok_or(UiError::BadRequest(
        "Choose a project scope to manage extensions.",
    ))?;
    let next_state = if f.state == "enabled" {
        "disabled"
    } else {
        "enabled"
    };
    registry_admin::service(&state)
        .set_extension_state(
            project.as_uuid(),
            f.registry_id,
            &f.name,
            &f.version,
            next_state,
            "owner",
        )
        .await
        .map_err(|e| UiError::Invalid(e.to_string()))?;
    Ok(Redirect::to("/ui/engine/registry").into_response())
}

fn is_registry_config_change(change: &PendingChange) -> bool {
    matches!(
        change.kind.as_str(),
        "registry_subscription" | "extension_enable"
    )
}

/// A token for the registry entries an `extension_enable` change would approve: the hex
/// SHA-256 of their sorted `registry:name:version:checksum` lines, so an approval can tell
/// that a refresh changed them after the owner reviewed the page. One line of hex, because a
/// browser rewrites a hidden field's line breaks to CRLF on submit.
fn reviewed_entries(
    change: &PendingChange,
    registries: &[crate::service::registry::RegistryView],
) -> String {
    if change.kind != "extension_enable" {
        return String::new();
    }
    let mut lines = change
        .to_value
        .as_ref()
        .and_then(|v| v.get("enable"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .flat_map(|name| {
            registries.iter().flat_map(move |r| {
                r.entries
                    .iter()
                    .filter(move |e| e.name == name)
                    .map(move |e| format!("{}:{}:{}:{}", r.id, e.name, e.version, e.checksum))
            })
        })
        .collect::<Vec<_>>();
    lines.sort();
    sha2::Sha256::digest(lines.join("\n").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn pending_row(
    change: PendingChange,
    registries: &[crate::service::registry::RegistryView],
    live: &[crate::store::ConfigSnapshot],
) -> PendingRow {
    let reviewed = reviewed_entries(&change, registries);
    let rules = super::settings::rule_changes(&change, live);
    let permissions = if change.kind == "extension_enable" {
        change
            .to_value
            .as_ref()
            .and_then(|v| v.get("enable"))
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .filter_map(|name| {
                registries.iter().find_map(|r| {
                    r.entries.iter().find(|e| e.name == name).map(|e| {
                        format!(
                            "{}: {}",
                            name,
                            e.permissions
                                .iter()
                                .map(|p| permission_words(p))
                                .collect::<Vec<_>>()
                                .join("; ")
                        )
                    })
                })
            })
            .collect()
    } else {
        vec![]
    };
    PendingRow {
        id: change.id.to_string(),
        kind: if change.kind == "registry_subscription" {
            "Registry subscriptions".into()
        } else {
            "Extension enable and disable choices".into()
        },
        subject: change.subject,
        from: change
            .from_value
            .map(|v| v.to_string())
            .unwrap_or_else(|| "(none)".into()),
        to: change
            .to_value
            .map(|v| v.to_string())
            .unwrap_or_else(|| "(none)".into()),
        permissions,
        reviewed,
        rules,
    }
}

pub(super) async fn review_pending(
    State(state): State<AppState>,
    Form(f): Form<PendingForm>,
) -> UiResult<Response> {
    if !["approve", "reject"].contains(&f.decision.as_str()) {
        return Err(UiError::Invalid("Choose approve or reject.".into()));
    }
    let pending = state
        .store
        .open_pending_changes()
        .await?
        .into_iter()
        .find(|c| c.id == f.id)
        .ok_or(UiError::NotFound("pending config change"))?;
    if !is_registry_config_change(&pending) {
        return Err(UiError::Invalid(
            "This review action is only for registry config changes.".into(),
        ));
    }
    if f.decision == "approve" {
        if pending.kind == "extension_enable" {
            let registries = registry_admin::service(&state)
                .list()
                .await
                .map_err(|e| UiError::Internal(e.to_string()))?;
            // The token is one line of hex (`reviewed_entries`), so a browser's CRLF
            // rewrite of hidden fields cannot change it.
            if reviewed_entries(&pending, &registries) != f.reviewed {
                return Err(UiError::Invalid(
                    "A registry changed since you opened this review. Reload the Registry tab and review the change again.".into(),
                ));
            }
            apply_extension_config_change_atomic(&state, &pending).await?;
            return Ok(Redirect::to("/ui/engine/registry").into_response());
        }
        apply_registry_config_change(&state, &pending).await?;
        return Ok(Redirect::to("/ui/engine/registry").into_response());
    }
    state
        .store
        .decide_pending_change(
            f.id,
            if f.decision == "approve" {
                "approved"
            } else {
                "rejected"
            },
            "owner",
            state.clock.now(),
        )
        .await?;
    Ok(Redirect::to("/ui/engine/registry").into_response())
}

async fn apply_extension_config_change_atomic(
    state: &AppState,
    change: &PendingChange,
) -> UiResult<()> {
    use std::collections::BTreeMap;

    let target = change
        .to_value
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| UiError::Invalid("The proposed extension choices are invalid.".into()))?;
    let previous = change
        .from_value
        .as_ref()
        .and_then(serde_json::Value::as_object);
    let names = |value: Option<&serde_json::Value>| -> Vec<String> {
        value
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let mut actions = BTreeMap::<String, bool>::new();
    for name in names(target.get("enable")) {
        actions.insert(name, true);
    }
    for name in names(target.get("disable")) {
        actions.insert(name, false);
    }
    for name in names(previous.and_then(|old| old.get("enable"))) {
        actions.entry(name).or_insert(false);
    }
    // A repo's own `local.*` rules need no registry approval: the stored `enable` list below
    // turns them on, in shadow.
    actions.retain(|name, _| !name.starts_with("local."));
    let layer = change
        .subject
        .split_once('/')
        .map(|(layer, _)| layer)
        .ok_or_else(|| UiError::Invalid("The pending change has no config layer.".into()))?;
    let config_project = if layer == "workspace" {
        None
    } else {
        Some(Uuid::parse_str(layer).map_err(|_| {
            UiError::Invalid("The pending change has an invalid project scope.".into())
        })?)
    };
    let project_ids = if let Some(project_id) = config_project {
        vec![project_id]
    } else {
        state
            .store
            .list_projects()
            .await?
            .into_iter()
            .map(|project| project.id.as_uuid())
            .collect::<Vec<_>>()
    };
    let has_enable = actions.values().any(|enabled| *enabled);
    if project_ids.is_empty() && has_enable {
        return Err(UiError::Invalid(
            "This workspace enables extensions, but there are no projects to receive the per-project approvals. Create or register a project, then review this change again.".into(),
        ));
    }

    // Resolve every enabled name unambiguously before preparing any writes. A disable acts
    // on the existing approvals, so it needs no current registry entry: an extension removed
    // from its registry can still be switched off.
    let service = registry_admin::service(state);
    let registries = service
        .list()
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    let mut entries = BTreeMap::new();
    for name in actions
        .iter()
        .filter(|(_, enabled)| **enabled)
        .map(|(name, _)| name)
    {
        let matching = registries
            .iter()
            .flat_map(|registry| {
                registry
                    .entries
                    .iter()
                    .filter(move |entry| entry.name == *name)
                    .map(move |entry| (registry, entry))
            })
            .collect::<Vec<_>>();
        if matching.len() != 1 {
            return Err(UiError::Invalid(if matching.is_empty() {
                format!("Extension {name} is not in a subscribed registry.")
            } else {
                format!(
                    "Extension {name} appears in more than one subscribed registry; resolve the duplicate before applying this change."
                )
            }));
        }
        entries.insert(name.clone(), matching[0]);
    }

    let now = state.clock.now();
    let mut approval_writes = Vec::<ExtensionApprovalWrite>::new();
    let mut audit_writes = Vec::<ExtensionAuditWrite>::new();
    for project_id in project_ids {
        let existing = state.store.extension_approvals(project_id).await?;
        for (name, enabled) in &actions {
            if !enabled {
                for old in existing.iter().filter(|approval| approval.name == *name) {
                    approval_writes.push(ExtensionApprovalWrite {
                        project_id,
                        registry_id: old.registry_id,
                        name: old.name.clone(),
                        version: old.version.clone(),
                        checksum: old.checksum.clone(),
                        permissions: old.permissions.clone(),
                        mode: old.mode.clone(),
                        state: "disabled".into(),
                        now,
                        clears_pin: false,
                    });
                    audit_writes.push(ExtensionAuditWrite {
                        id: Uuid::now_v7(),
                        project_id: Some(project_id),
                        registry_id: Some(old.registry_id),
                        extension_name: Some(old.name.clone()),
                        action: "extension.disabled_from_config".into(),
                        outcome: Some("ok".into()),
                        actor: Some("owner".into()),
                        created_at: now,
                    });
                }
                continue;
            }
            let (registry, entry) = entries[name];
            let old = existing.iter().find(|approval| {
                approval.registry_id == registry.id
                    && approval.name == *name
                    && approval.version == entry.version
                    && approval.checksum == entry.checksum
            });
            if entry.kind == "check-rules" && old.is_none() {
                return Err(UiError::Invalid(format!(
                    "Approve {name} for the project in Registry first to create a check-rule proposal."
                )));
            }
            if entry.kind == "skill-source" && old.is_none() {
                return Err(UiError::Invalid(format!(
                    "Approve {name} for the project in Registry first: approving reads the repository and subscribes to it."
                )));
            }
            approval_writes.push(ExtensionApprovalWrite {
                project_id,
                registry_id: registry.id,
                name: entry.name.clone(),
                version: entry.version.clone(),
                checksum: entry.checksum.clone(),
                permissions: serde_json::json!(entry.permissions),
                mode: old.map_or_else(|| "shadow".into(), |approval| approval.mode.clone()),
                state: "enabled".into(),
                now,
                // A file enables, it never approves: an existing pin is kept.
                clears_pin: false,
            });
            audit_writes.push(ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id: Some(project_id),
                registry_id: Some(registry.id),
                extension_name: Some(entry.name.clone()),
                action: "extension.approved_from_config".into(),
                outcome: Some("ok".into()),
                actor: Some("owner".into()),
                created_at: now,
            });
        }
    }
    if approval_writes.is_empty() && has_enable {
        return Err(UiError::Invalid(
            "No project has an approval for an extension in this change. Approve an extension for a project in the Registry tab first, or reject this change.".into(),
        ));
    }

    let snapshot = state
        .store
        .live_config_snapshots()
        .await?
        .into_iter()
        .find(|snapshot| {
            snapshot.project_id == config_project
                && snapshot.path
                    == if config_project.is_some() {
                        ".axle/config.toml"
                    } else {
                        "axle.toml"
                    }
        })
        .ok_or(UiError::Conflict(
            "The config file changed while this review was open. Refresh and review again.".into(),
        ))?;
    let mut parsed = snapshot
        .parsed_json
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    parsed
        .as_object_mut()
        .ok_or_else(|| UiError::Invalid("The stored config snapshot is not an object.".into()))?
        .insert(
            "extensions".into(),
            change.to_value.clone().unwrap_or_default(),
        );
    let write = ConfigSnapshotWrite {
        id: Uuid::now_v7(),
        project_id: snapshot.project_id,
        source_id: snapshot.source_id,
        commit_sha: snapshot.commit_sha,
        path: snapshot.path,
        blob_sha: snapshot.blob_sha,
        parsed_json: Some(parsed),
        errors: snapshot.errors,
        state: "applied".into(),
        // After the snapshot it replaces, so it is the newest: the live one.
        created_at: now.max(snapshot.created_at + time::Duration::microseconds(1)),
    };
    // A skill source's switch is its project's source switch (as the Registry tab's kill
    // switch sets it), applied once the approvals are written. The repo comes from the
    // approved entry, so a refreshed or dropped entry is still switched.
    let mut switches = Vec::<(Uuid, String, bool)>::new();
    for a in &approval_writes {
        // An approval whose entry no read holds switches only the approval: a file can always
        // turn off an extension it can no longer resolve.
        let entry = crate::service::registry::approved_entry(
            &*state.store,
            a.registry_id,
            &a.name,
            &a.version,
            &a.checksum,
        )
        .await?;
        let repo = match &entry {
            Some(e) => crate::service::registry::skill_source_repo(&*state.store, e).await?,
            None => None,
        };
        if let Some(repo) = repo {
            switches.push((a.project_id, repo, a.state == "enabled"));
        }
    }
    state
        .store
        .approve_extension_config_change(
            &ExtensionConfigReviewWrite {
                pending_id: change.id,
                actor: "owner".into(),
                now,
                snapshot: write,
                approvals: approval_writes,
                audits: audit_writes,
            },
            snapshot.id,
        )
        .await?;
    for (project_id, repo, enabled) in switches {
        state
            .store
            .set_source_disable(
                project_id,
                crate::service::skills::KIND_SOURCE,
                &repo,
                !enabled,
                now,
            )
            .await?;
    }
    Ok(())
}

async fn apply_registry_config_change(state: &AppState, change: &PendingChange) -> UiResult<()> {
    let target = change
        .to_value
        .clone()
        .ok_or_else(|| UiError::Invalid("The pending change has no proposed value.".into()))?;
    let subscriptions = target.as_array().ok_or_else(|| {
        UiError::Invalid("The proposed registry subscriptions are invalid.".into())
    })?;
    let layer = change
        .subject
        .split_once('/')
        .map(|(layer, _)| layer)
        .ok_or_else(|| UiError::Invalid("The pending change has no config layer.".into()))?;
    let project_id = if layer == "workspace" {
        None
    } else {
        Some(Uuid::parse_str(layer).map_err(|_| {
            UiError::Invalid("The pending change has an invalid project scope.".into())
        })?)
    };
    let file_path = if project_id.is_some() {
        ".axle/config.toml"
    } else {
        "axle.toml"
    };
    let live = state.store.live_config_snapshots().await?;
    let snapshot = live
        .iter()
        .find(|s| s.project_id == project_id && s.path == file_path)
        .cloned()
        .ok_or(UiError::Conflict(
            "The config file changed while this review was open. Refresh and review again.".into(),
        ))?;
    // The repos each other live config layer declares: a subscription one file drops stays
    // while another still declares it.
    let other_layers: Vec<(String, String)> = live
        .iter()
        .filter(|s| s.id != snapshot.id)
        .flat_map(|s| {
            let layer = match s.project_id {
                Some(p) => format!("project {p} {}", s.path),
                None => s.path.clone(),
            };
            s.parsed_json
                .as_ref()
                .and_then(|p| p.get("registries"))
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|sub| sub.get("repo").and_then(serde_json::Value::as_str))
                .filter_map(|repo| crate::service::registry::parse_spec(repo).ok())
                .map(move |(repo, _)| (repo.to_string(), layer.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let this_layer = match project_id {
        Some(p) => format!("project {p} {file_path}"),
        None => file_path.to_string(),
    };
    let previous_repos: Vec<String> = change
        .from_value
        .as_ref()
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|sub| sub.get("repo").and_then(serde_json::Value::as_str))
        .map(|repo| {
            crate::service::registry::parse_spec(repo)
                .map(|(repo, _)| repo.to_string())
                .map_err(|e| UiError::Invalid(e.to_string()))
        })
        .collect::<UiResult<_>>()?;
    let service = registry_admin::service(state);
    let mut desired = Vec::new();
    let mut reads = Vec::new();
    for sub in subscriptions {
        let repo = sub
            .get("repo")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| UiError::Invalid("A registry subscription has no repository.".into()))?;
        let rev = sub
            .get("rev")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                UiError::Invalid("A registry subscription has no pinned revision.".into())
            })?;
        let repo = crate::service::registry::parse_spec(repo)
            .map(|(repo, _)| repo.to_string())
            .map_err(|e| UiError::Invalid(e.to_string()))?;
        let read = service
            .prepare_config_subscription(&format!("{repo}@{rev}"))
            .await
            .map_err(|e| UiError::Invalid(e.to_string()))?;
        desired.push(repo);
        reads.push(read);
    }
    let existing = state.store.list_extension_registries().await?;
    let mut removals = Vec::new();
    let mut dropped = false;
    let mut audits = Vec::new();
    for registry in existing
        .iter()
        .filter(|registry| registry.state != "removed")
    {
        let existing_repo = crate::service::registry::parse_spec(&registry.repo)
            .map(|(repo, _)| repo.to_string())
            .map_err(|e| UiError::Invalid(e.to_string()))?;
        if previous_repos.iter().any(|repo| repo == &existing_repo)
            && !desired.iter().any(|repo| repo == &existing_repo)
        {
            let kept_by_layer = other_layers
                .iter()
                .find(|(repo, _)| repo == &existing_repo)
                .map(|(_, layer)| layer);
            dropped = true;
            if kept_by_layer.is_none() {
                removals.push(registry.id);
            }
            audits.push(ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id,
                registry_id: Some(registry.id),
                extension_name: None,
                action: if kept_by_layer.is_some() {
                    "registry.dropped_from_config_layer".into()
                } else {
                    "registry.removed_from_config".into()
                },
                outcome: Some(match kept_by_layer {
                    Some(other) => {
                        format!("dropped by {this_layer}; kept: {other} still declares it")
                    }
                    None => format!("removed: dropped by {this_layer}"),
                }),
                actor: Some("owner".into()),
                created_at: state.clock.now(),
            });
        }
    }
    for read in &reads {
        audits.push(ExtensionAuditWrite {
            id: Uuid::now_v7(),
            project_id: None,
            registry_id: Some(read.registry.id),
            extension_name: None,
            action: "registry.added_from_config".into(),
            outcome: Some("ok".into()),
            actor: Some("owner".into()),
            created_at: state.clock.now(),
        });
    }
    let mut parsed = snapshot
        .parsed_json
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    parsed
        .as_object_mut()
        .ok_or_else(|| UiError::Invalid("The stored config snapshot is not an object.".into()))?
        .insert("registries".into(), target);
    let write = ConfigSnapshotWrite {
        id: Uuid::now_v7(),
        project_id: snapshot.project_id,
        source_id: snapshot.source_id,
        commit_sha: snapshot.commit_sha,
        path: snapshot.path,
        blob_sha: snapshot.blob_sha,
        parsed_json: Some(parsed),
        errors: snapshot.errors,
        state: "applied".into(),
        created_at: state
            .clock
            .now()
            .max(snapshot.created_at + time::Duration::microseconds(1)),
    };
    state
        .store
        .approve_registry_config_change(&RegistryConfigReviewWrite {
            pending_id: change.id,
            actor: "owner".into(),
            now: state.clock.now(),
            snapshot: write,
            replaces: snapshot.id,
            // The keep-or-remove decision read every live layer: the store refuses it if
            // they changed since.
            live_layers: if dropped {
                live.iter().map(|s| s.id).collect()
            } else {
                Vec::new()
            },
            reads,
            removals,
            audits,
        })
        .await
        .map_err(|error| {
            UiError::Conflict(format!(
                "The config proposal could not be applied atomically: {error}"
            ))
        })?;
    Ok(())
}
