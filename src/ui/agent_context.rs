//! Read-only context composition and previews, with edits routed through Settings.

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{UiResult, html};
use crate::domain::ProjectId;
use crate::http::AppState;
use crate::service::skills::{self, Dropped, KIND_SKILL, KIND_SOURCE};
use crate::service::sources::{self, Mode, Policy};
use crate::service::{context, settings};
use crate::store::StoreError;

#[derive(Deserialize, Default)]
pub struct ContextQuery {
    pub scope: Option<String>,
}

#[derive(Template)]
#[template(path = "agent_context.html")]
struct Page {
    shell: Shell,
    scope: String,
    name: String,
    owner: String,
    project: String,
    composed: String,
    claude_hook_preview: String,
    codex_hook_preview: String,
    codex_system_message: String,
    server_instructions: &'static str,
    composed_chars: usize,
    claude_hook_chars: usize,
    codex_hook_chars: usize,
    server_chars: usize,
    csrf: String,
    /// The project whose switches the page shows; `None` for the workspace defaults.
    project_id: Option<String>,
    sources: Vec<SourceRow>,
    skills: Vec<SkillRow>,
    updates: Vec<UpdateCard>,
    /// "Add for all projects": the server has one owner (no member accounts), so all of the
    /// owner's projects are the whole workspace.
    single_owner: bool,
    back: String,
    disabled_skills: Vec<String>,
    dropped: Vec<Dropped>,
    skill_errors: Vec<String>,
    plugins: Vec<PluginRow>,
}

/// One machine's plugin from an expected source, with the answer it gave (Skills 18).
struct PluginRow {
    host: String,
    harness: String,
    repo: String,
    /// The plugin's name; empty on the row that says nothing from the source is installed.
    plugin: String,
    project: String,
    /// The project id the answer is stored for; empty for a machine-wide one.
    project_id: String,
    installed: String,
    scope: String,
    /// The answer in the question's words; `None`: not answered.
    answer: Option<String>,
}

struct SourceRow {
    repo: String,
    commit: String,
    applies: String,
    mode: String,
    why: &'static str,
    /// `official` (the official marketplace) or `untrusted`.
    trust: &'static str,
    policy: String,
    updates: String,
    license: String,
    dropped: Vec<String>,
    state: &'static str,
    /// The per-project switch: shown on a project's page for a served source that applies.
    switch: bool,
    disabled: bool,
    locked: bool,
    /// For a config-file source, which file: it is changed there, not on this page.
    from: Option<&'static str>,
    /// The fleet switch: offered for a workspace source that has plugins to install.
    auto_install_offer: bool,
    auto_install: bool,
}

struct SkillRow {
    name: String,
    description: String,
    source: String,
    commit: String,
    digest: String,
    locked: bool,
}

/// An open `source_update` change, with its per-file diffs.
struct UpdateCard {
    id: String,
    title: String,
    explain: String,
    reasons: Vec<String>,
    files: Vec<FileDiff>,
    more: u64,
}

struct FileDiff {
    path: String,
    status: String,
    diff: Option<String>,
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// The ref's commits past the served one, as far as the last add, refresh or poll read them.
/// A poll that saw another head since the count was taken makes the count stale.
fn updates_line(s: &crate::store::AgentSource) -> String {
    let served = skills::commit_of(s);
    if let Some(seen) = s.seen_commit.as_deref().filter(|seen| *seen != served) {
        return format!("Behind: newer commit {} seen", short(seen));
    }
    match (s.behind_by, s.behind_of.as_deref()) {
        (Some(0), Some(of)) if of == served => "Up to date".into(),
        (Some(1), Some(of)) if of == served => "1 commit behind".into(),
        (Some(n), Some(of)) if of == served => format!("{n} commits behind"),
        _ if s.seen_commit.is_some() => "Up to date at the last poll".into(),
        _ => "Not checked yet: Refresh reads it".into(),
    }
}

fn update_card(c: crate::store::PendingChange) -> UpdateCard {
    let v = c.to_value.unwrap_or_default();
    let text = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
    let (from, to) = (short(&text("from")), short(&text("to")));
    let repo = c.subject;
    let (title, explain) = match v["kind"].as_str() {
        Some("auto") => (
            format!("{repo} changed without review: {from} to {to}"),
            format!("Approve keeps {to}; Reject reverts to {from}."),
        ),
        Some("gone") => (
            format!("{repo} moved, was deleted or was transferred: pinned at {from}"),
            "Approve follows it again; Reject keeps it pinned.".into(),
        ),
        _ => (
            format!("{repo} update: {from} to {to}"),
            format!("Approve serves {to}; Reject keeps serving {from}."),
        ),
    };
    UpdateCard {
        id: c.id.to_string(),
        title,
        explain,
        reasons: v["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r.as_str().map(str::to_owned))
            .collect(),
        files: v["files"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| FileDiff {
                path: f["path"].as_str().unwrap_or_default().to_owned(),
                status: f["status"].as_str().unwrap_or_default().to_owned(),
                diff: f["diff"].as_str().map(str::to_owned),
            })
            .collect(),
        more: v["more_files"].as_u64().unwrap_or(0),
    }
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(query): Query<ContextQuery>,
) -> UiResult<Response> {
    let requested = match query.scope.as_deref() {
        Some(raw) if !raw.is_empty() && raw != "user" => Some(
            raw.parse::<ProjectId>()
                .map_err(|_| super::views::UiError::NotFound("No such project."))?,
        ),
        Some(_) => None,
        None => session.scope,
    };
    let project = match requested {
        Some(id) => state.store.get_project(id).await?,
        None => None,
    };
    if query
        .scope
        .as_deref()
        .is_some_and(|raw| !raw.is_empty() && raw != "user")
        && project.is_none()
    {
        return Err(super::views::UiError::NotFound("No such project."));
    }
    let scope = project
        .as_ref()
        .map_or_else(|| "user".to_string(), |p| p.id.to_string());
    let effective = settings::effective(&*state.store, project.as_ref().map(|p| p.id)).await?;
    let layer = |project: bool| {
        effective
            .get(context::KEY)
            .and_then(|s| {
                let value = if project {
                    s.project.as_ref()
                } else {
                    s.user.as_ref()
                }?;
                value.as_str().map(str::to_owned)
            })
            .unwrap_or_default()
    };
    let owner = layer(false);
    let project_text = layer(true);
    let served = state.session_skills(project.as_ref()).await?;
    let composed = context::compose_with(&effective, &served, None).instructions;
    let locks = skills::workspace_locks(&*state.store).await?;
    let disables = match &project {
        Some(p) => state.store.source_disables(p.id.as_uuid()).await?,
        None => vec![],
    };
    let names: std::collections::HashMap<String, String> = state
        .store
        .list_projects()
        .await?
        .into_iter()
        .flat_map(|p| {
            [
                (p.id.to_string(), p.display_name.clone()),
                (p.key, p.display_name),
            ]
        })
        .collect();
    let official = crate::service::sources::official_repo(&*state.store).await;
    let stored = state.store.list_sources().await?;
    let live = state.store.live_config_snapshots().await?;
    let (from_files, file_disables) = skills::file_sources(&live, project.as_ref());
    state.look_up_source_bumps().await;
    let bumps = state.source_bumps.clone();
    // A config-file source is read-only here, labelled with its file, and not served where
    // a source added here takes its place (`skills::shadows`).
    let files = from_files.into_iter().map(|s| {
        let from = match s.origin.as_deref() {
            Some(".axle/config.toml") => "From this project's .axle/config.toml",
            _ => "From the workspace repo's axle.toml",
        };
        let shadowed = stored.iter().any(|x| {
            x.repo.eq_ignore_ascii_case(&s.repo)
                && !skills::official_pending(x)
                && skills::shadows(x, project.as_ref())
        });
        (s, Some((from, shadowed)))
    });
    let sources = stored
        .iter()
        .cloned()
        .map(|s| (s, None))
        .chain(files)
        .map(|(s, file)| {
            let servable = skills::servable(&s) && !skills::official_pending(&s);
            let layer = skills::layer(&s, project.as_ref());
            // Serving applies the project file's `[context] disable` to every source.
            let by_file = file_disables
                .iter()
                .any(|d| d.kind == KIND_SOURCE && d.target == s.repo);
            let disabled = by_file
                || disables
                    .iter()
                    .any(|d| d.kind == KIND_SOURCE && d.target == s.repo);
            let locked = skills::locked(&locks, &s.repo);
            let state = match () {
                _ if file.is_some_and(|(_, shadowed)| shadowed) => {
                    "Not served: the source added here takes its place"
                }
                _ if !servable => "Not served",
                _ if project.is_some() && layer.is_none() => "Not for this project",
                _ if project.is_none() && layer.is_none() => "Served to its projects",
                _ if locked && disabled => "Locked by axle.toml: the disable is ignored",
                _ if locked => "Locked by axle.toml",
                _ if by_file => "Off for this project (by .axle/config.toml)",
                _ if disabled => "Off for this project",
                _ => "Served",
            };
            SourceRow {
                commit: short(skills::commit_of(&s)),
                applies: match s.applies_to.as_array() {
                    None => "All projects".into(),
                    Some(ids) => ids
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(|id| names.get(id).map_or(id, String::as_str))
                        .collect::<Vec<_>>()
                        .join(", "),
                },
                mode: s.mode.clone(),
                why: skills::mode_why(&s),
                trust: if crate::service::sources::is_official(&s.repo, official.as_deref()) {
                    "official"
                } else {
                    "untrusted"
                },
                policy: s.policy.clone(),
                updates: if file.is_some() {
                    match crate::service::sources::bumps::label(&s, &bumps) {
                        Some(follows) => format!("Pinned at the commit its file names; {follows}"),
                        None => "Pinned at the commit its file names".into(),
                    }
                } else {
                    updates_line(&s)
                },
                license: s.license.clone().unwrap_or_else(|| "Not reported".into()),
                dropped: served
                    .dropped
                    .iter()
                    .filter(|d| d.source.eq_ignore_ascii_case(&s.repo))
                    // A row of the same repo that is not served did not drop them.
                    .filter(|_| servable && !file.is_some_and(|(_, shadowed)| shadowed))
                    .map(|d| format!("{}: {}", d.name, d.reason))
                    .collect(),
                state,
                switch: file.is_none()
                    && project.is_some()
                    && servable
                    && layer.is_some()
                    && !by_file,
                disabled,
                locked,
                from: file.map(|(from, _)| from),
                auto_install_offer: file.is_none()
                    && s.applies_to == serde_json::json!("all")
                    && s.mode != "serve",
                auto_install: s.auto_install,
                repo: s.repo,
            }
        })
        .collect();
    let updates = state
        .store
        .open_pending_changes()
        .await?
        .into_iter()
        .filter(|c| c.kind == sources::updates::KIND)
        .map(update_card)
        .collect();
    let disabled_skills = disables
        .iter()
        .filter(|d| d.kind == KIND_SKILL)
        .map(|d| d.target.clone())
        .collect();
    let skill_rows = served
        .skills
        .iter()
        .map(|x| SkillRow {
            name: x.name.clone(),
            description: crate::shared::untrusted::fragment(
                &x.description,
                skills::DESCRIPTION_CHARS,
            ),
            source: x.source.clone(),
            commit: short(&x.commit),
            digest: skills::digest(&x.skill),
            locked: x.locked,
        })
        .collect();
    let context = context::Context {
        instructions: composed.clone(),
        bundle_rev: context::rev(&composed),
    };
    let codex_prompt = effective
        .get("harness.codex.opening_prompt")
        .and_then(|s| s.project.as_ref().or(s.user.as_ref()))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let (claude_hook_preview, _) =
        crate::hook::preview_session_start(&context, crate::hook::Harness::ClaudeCode, None);
    let (codex_hook_preview, codex_system_message) =
        crate::hook::preview_session_start(&context, crate::hook::Harness::Codex, codex_prompt);
    let codex_system_message = codex_system_message.unwrap_or_default();
    let server_instructions = crate::mcp::INSTRUCTIONS;
    let plugins = plugin_rows(&state, project.as_ref().map(|p| p.id.as_uuid()), &names).await?;
    let name = project
        .as_ref()
        .map(|p| p.display_name.clone())
        .unwrap_or_else(|| "Workspace defaults".to_string());
    let page = Page {
        shell: Shell::load(&state, &session, Nav::Settings).await?,
        name,
        owner,
        project: project_text,
        composed_chars: composed.chars().count(),
        claude_hook_chars: claude_hook_preview.chars().count(),
        codex_hook_chars: codex_hook_preview.chars().count() + codex_system_message.chars().count(),
        server_chars: server_instructions.chars().count(),
        composed,
        claude_hook_preview,
        codex_hook_preview,
        codex_system_message,
        server_instructions,
        csrf: session.csrf.clone(),
        project_id: project.as_ref().map(|p| p.id.to_string()),
        sources,
        skills: skill_rows,
        updates,
        single_owner: true,
        back: back_to(&scope),
        disabled_skills,
        dropped: served.dropped,
        skill_errors: served.errors,
        plugins,
        scope,
    };
    html(&page)
}

/// Each machine's plugins from expected sources with their answers: every project's, or one
/// project's and the machine-wide ones. A row per machine, harness, source, plugin and
/// project; an answer for a project whose install is machine-wide shows that install.
async fn plugin_rows(
    state: &AppState,
    only: Option<uuid::Uuid>,
    names: &std::collections::HashMap<String, String>,
) -> UiResult<Vec<PluginRow>> {
    use crate::store::{PluginAnswer, PluginInstall};
    type Key = (String, String, String, String, Option<uuid::Uuid>);
    let installs = state.store.list_plugin_installs().await?;
    let answers = state.store.list_plugin_answers().await?;
    let key = |host: &str, harness: &str, repo: &str, plugin: &str, at| -> Key {
        let name = plugin.split('@').next().unwrap_or_default();
        (
            host.into(),
            harness.into(),
            repo.to_ascii_lowercase(),
            name.into(),
            at,
        )
    };
    let mut rows: std::collections::BTreeMap<Key, (Option<&PluginInstall>, Option<&PluginAnswer>)> =
        Default::default();
    for i in &installs {
        rows.entry(key(&i.host, &i.harness, &i.repo, &i.plugin, i.project_id))
            .or_default()
            .0 = Some(i);
    }
    for a in &answers {
        rows.entry(key(&a.host, &a.harness, &a.repo, &a.plugin, a.project_id))
            .or_default()
            .1 = Some(a);
    }
    let machine_wide = |k: &Key| {
        let wide = (k.0.clone(), k.1.clone(), k.2.clone(), k.3.clone(), None);
        rows.get(&wide).and_then(|r| r.0)
    };
    Ok(rows
        .iter()
        .filter(|(k, _)| only.is_none() || k.4.is_none() || k.4 == only)
        .map(|(k, (install, answer))| {
            let install = install.or_else(|| k.4.and(machine_wide(k)));
            let installed = install.filter(|i| i.installed);
            PluginRow {
                host: k.0.clone(),
                harness: k.1.clone(),
                // The answer's spelling first: Ask again deletes by it.
                repo: answer
                    .map(|a| a.repo.clone())
                    .or_else(|| install.map(|i| i.repo.clone()))
                    .unwrap_or_default(),
                plugin: k.3.clone(),
                project: match k.4 {
                    None => "All projects (machine-wide)".into(),
                    Some(id) => names
                        .get(&id.to_string())
                        .cloned()
                        .unwrap_or_else(|| id.to_string()),
                },
                project_id: k.4.map(|id| id.to_string()).unwrap_or_default(),
                installed: match installed {
                    None => "Not installed".into(),
                    Some(i) => match (&i.version, &i.git_commit_sha) {
                        (Some(v), Some(c)) => format!("{v}, commit {}", short(c)),
                        (Some(v), None) => v.clone(),
                        (None, Some(c)) => format!("Commit {}", short(c)),
                        (None, None) => "Installed, version not reported".into(),
                    },
                },
                scope: match installed {
                    None => "None".into(),
                    Some(i) => format!(
                        "{}{}",
                        i.install_scope.as_deref().unwrap_or("Not reported"),
                        if i.auto_update == Some(true) {
                            ", auto-update on"
                        } else {
                            ""
                        }
                    ),
                },
                answer: answer.map(|a| match a.answer.as_str() {
                    "installed" => "Installed".to_string(),
                    "later" => "Not now".into(),
                    "never" => "Never".into(),
                    "updated" => "Updated".into(),
                    "switched_off" => "Switched off here".into(),
                    "left_on" => "Left on".into(),
                    "skip" => format!(
                        "Skip this version ({})",
                        a.version
                            .as_deref()
                            .map_or("unknown", crate::service::plugin_asks::label)
                    ),
                    other => other.into(),
                }),
            }
        })
        .collect())
}

#[derive(Deserialize)]
pub struct AskAgainForm {
    pub host: String,
    pub harness: String,
    pub repo: String,
    pub plugin: String,
    /// A project id; empty for a machine-wide answer.
    #[serde(default)]
    pub project: String,
    /// The page to return to: `user` or a project id.
    #[serde(default)]
    pub scope: String,
}

/// "Ask again": forgets one machine's answer, so the question comes back at its next
/// session start.
pub async fn ask_again(
    State(state): State<AppState>,
    Form(form): Form<AskAgainForm>,
) -> UiResult<Response> {
    let project_id = match form.project.as_str() {
        "" => None,
        raw => Some(
            raw.parse::<uuid::Uuid>()
                .map_err(|_| super::views::UiError::NotFound("No such project."))?,
        ),
    };
    let scope = form_scope(&state, &form.scope).await?;
    let found = state
        .store
        .delete_plugin_answer(&crate::store::PluginAnswerKey {
            host: form.host,
            harness: form.harness,
            project_id,
            repo: form.repo,
            plugin: form.plugin,
        })
        .await?;
    if !found {
        return Err(super::views::UiError::NotFound("No such answer."));
    }
    Ok(Redirect::to(&format!(
        "/ui/settings/context?scope={}#context-plugins",
        scope_word(scope.as_ref())
    ))
    .into_response())
}

#[derive(Deserialize)]
pub struct SwitchForm {
    pub project: String,
    pub kind: String,
    pub target: String,
    /// `off` turns it off for the project; anything else turns it back on.
    pub state: String,
}

/// Turns a source or a skill off for one project, or back on. A disable of a source the
/// workspace repo locks is stored but ignored, and the page shows why.
pub async fn switch(
    State(state): State<AppState>,
    Form(form): Form<SwitchForm>,
) -> UiResult<Response> {
    let id = form
        .project
        .parse::<ProjectId>()
        .map_err(|_| super::views::UiError::NotFound("No such project."))?;
    let project = state
        .store
        .get_project(id)
        .await?
        .ok_or(super::views::UiError::NotFound("No such project."))?;
    let target = form.target.trim();
    if ![KIND_SOURCE, KIND_SKILL].contains(&form.kind.as_str())
        || target.is_empty()
        || target.len() > 200
    {
        return Err(super::views::UiError::Invalid(
            "Name a source repository or a skill.".into(),
        ));
    }
    state
        .store
        .set_source_disable(
            project.id.as_uuid(),
            &form.kind,
            target,
            form.state == "off",
            state.clock.now(),
        )
        .await?;
    Ok(Redirect::to(&format!(
        "/ui/settings/context?scope={}#context-skills",
        project.id
    ))
    .into_response())
}

/// The Agent context page of `scope` (`user` or a project id), at its sources.
fn back_to(scope: &str) -> String {
    format!("/ui/settings/context?scope={scope}#context-sources")
}

/// A source action's error as the page shows it: the service's words for a bad input.
fn refused(e: StoreError) -> super::views::UiError {
    match e {
        StoreError::Invalid(why) => super::views::UiError::Invalid(why),
        StoreError::NotFound(_) => super::views::UiError::NotFound("No such source."),
        e => e.into(),
    }
}

#[derive(Deserialize)]
pub struct SourceForm {
    pub repo: String,
    /// The page to return to: `user` or a project id.
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub mode: String,
    /// `all` or `project` (the page's project), for an add.
    #[serde(default)]
    pub applies: String,
    /// `pin` or `review`, for a pin.
    #[serde(default)]
    pub policy: String,
    /// `on` or `off`, for `auto-install`.
    #[serde(default)]
    pub state: String,
}

/// The form's scope, checked: `user`, or a project that exists.
async fn form_scope(state: &AppState, scope: &str) -> UiResult<Option<crate::domain::Project>> {
    if scope.is_empty() || scope == "user" {
        return Ok(None);
    }
    let id = scope
        .parse::<ProjectId>()
        .map_err(|_| super::views::UiError::NotFound("No such project."))?;
    Ok(Some(state.store.get_project(id).await?.ok_or(
        super::views::UiError::NotFound("No such project."),
    )?))
}

/// "Add for this project" or "Add for all projects": the same `sources::add` as
/// `axl sources add`, so the repository is read at its resolved commit before it is saved.
pub async fn add_source(
    State(state): State<AppState>,
    Form(form): Form<SourceForm>,
) -> UiResult<Response> {
    let project = form_scope(&state, &form.scope).await?;
    let applies_to = match (form.applies.as_str(), &project) {
        ("all", _) => serde_json::json!("all"),
        ("project", Some(p)) => serde_json::json!([p.id.to_string()]),
        _ => {
            return Err(super::views::UiError::Invalid(
                "Add a source for this project or for all projects.".into(),
            ));
        }
    };
    let mode = serde_json::from_value::<Mode>(serde_json::json!(form.mode))
        .map_err(|_| super::views::UiError::Invalid("Mode is auto, serve or install.".into()))?;
    let forge = crate::http::registry_admin::read_forge(&state);
    sources::add(
        &*state.store,
        forge.transport(),
        &form.repo,
        mode,
        applies_to,
        false,
        state.clock.now(),
    )
    .await
    .map_err(refused)?;
    Ok(Redirect::to(&back_to(&scope_word(project.as_ref()))).into_response())
}

fn scope_word(project: Option<&crate::domain::Project>) -> String {
    project.map_or_else(|| "user".into(), |p| p.id.to_string())
}

/// `refresh`, `pin`, `remove` or `auto-install` one source, through the same service as
/// `axl sources`.
pub async fn source_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    Form(form): Form<SourceForm>,
) -> UiResult<Response> {
    let project = form_scope(&state, &form.scope).await?;
    let now = state.clock.now();
    match action.as_str() {
        "refresh" => {
            let forge = crate::http::registry_admin::read_forge(&state);
            sources::refresh(&*state.store, forge.transport(), &form.repo, now)
                .await
                .map(drop)
        }
        "pin" => {
            let policy = match form.policy.as_str() {
                "pin" => Policy::Pin,
                "review" => Policy::Review,
                _ => {
                    return Err(super::views::UiError::Invalid(
                        "Pin a source, or unpin it to review.".into(),
                    ));
                }
            };
            sources::set_policy(&*state.store, &form.repo, policy, now)
                .await
                .map(drop)
        }
        "remove" => sources::remove_repo(&*state.store, &form.repo, now)
            .await
            .map(drop),
        // Owner only: the UI is the one place this switch is set (no MCP tool, no CLI).
        "auto-install" => {
            sources::set_auto_install(&*state.store, &form.repo, form.state == "on").await
        }
        _ => return Err(super::views::UiError::NotFound("No such action.")),
    }
    .map_err(refused)?;
    Ok(Redirect::to(&back_to(&scope_word(project.as_ref()))).into_response())
}
