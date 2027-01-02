//! The Engine page (`/ui/engine`): whether the delivery engine runs and how it is doing
//! (Health) and what it decided and did (Activity), including the rows an embedder's rule
//! only records. Read-only. Each tab is one entry of [`ENGINE_TABS`]; the page reads
//! `state.store`, which is bound to the viewer's scope, and `state.engine`, this process's
//! runtime for that scope. The old Shadow tab's URL redirects to Activity.

use super::components::{Cell, Column, DataTable, Nav, PickerOptions, ProjectPicker, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::views::{UiError, UiResult, ago, html};
use crate::delivery::engine::budget;
use crate::delivery::engine::status::{CredentialBudget, ShareView};
use crate::domain::DeliveryStage;
use crate::http::AppState;
use crate::service::engine_api;
use crate::service::engine_health::{
    EngineHealth, EngineMode, HealthWindow, QueueRow, QueueState, RepoNote, RepoRow,
};
use crate::service::settings;
use crate::store::{
    ActionMode, ActionOutcome, DecisionKind, DependencyNotice, ENGINE_ACTIONS_LIMIT,
    ENGINE_LIST_MAX, EngineAction, EngineActionFilter, NoticeKind, PrKey,
};

/// The Activity rule filter's word for the dependency notices (`dependency_notices`), listed
/// beside the engine's decisions though no engine rule writes them.
const DEPENDENTS: &str = "dependents";
/// At most this many dependency notices on Activity.
const NOTICES_MAX: u32 = 50;

/// The Engine page's tabs: (id, label, href). The first is what `/ui/engine` shows.
pub(super) const ENGINE_TABS: &[(&str, &str, &str)] = &[
    ("health", "Health", "/ui/engine"),
    ("activity", "Activity", "/ui/engine/activity"),
    ("registry", "Registry", "/ui/engine/registry"),
    ("effects", "Effects", "/ui/effects"),
];

const OUTCOMES: [ActionOutcome; 4] = [
    ActionOutcome::Pending,
    ActionOutcome::Done,
    ActionOutcome::Failed,
    ActionOutcome::Skipped,
];

#[derive(Debug, Default, Deserialize)]
pub(super) struct ActivityQuery {
    repo: Option<String>,
    pr: Option<String>,
    rule: Option<String>,
    outcome: Option<String>,
    credential: Option<String>,
    source: Option<String>,
    #[serde(default)]
    include_terminal_skips: bool,
}

/// A query value, `None` when absent or blank.
fn given(v: &Option<String>) -> Option<String> {
    v.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The Activity tab's filters as the form shows them.
#[derive(Debug, Default)]
pub(super) struct ActivityFilters {
    repo: String,
    pr: String,
    rule: String,
    outcome: String,
    credential: String,
    source: String,
    include_terminal_skips: bool,
}

pub(super) struct ActivityView {
    filters: ActivityFilters,
    /// The repository picker's first options (it searches `/ui/options/repos`).
    repos: PickerOptions,
    rows: Vec<EngineAction>,
    capped: bool,
    /// The rows' App installations' accounts, read once for the page.
    names: super::reason::InstallationNames,
    /// The newest dependency notices (rule `dependents`), newest first; `None` when a filter
    /// they have no field for is set.
    notices: Option<Vec<DependencyNotice>>,
}

/// One entry of the rule filter.
pub(super) struct RuleOption {
    id: &'static str,
    label: &'static str,
}

impl RuleOption {
    fn as_str(&self) -> &'static str {
        self.id
    }

    fn label(&self) -> &'static str {
        self.label
    }
}

/// One rule's owner, as the Owners table shows it.
pub(super) struct OwnerRow {
    id: &'static str,
    label: &'static str,
    /// `shadow` or `engine`.
    word: &'static str,
    /// The owner in words (`Engine acts`).
    text: &'static str,
    why: String,
}

/// A project whose own `delivery.engine_rules` replaces the defaults'.
pub(super) struct OwnerOverride {
    project: String,
    rules: String,
}

/// The listed projects whose stage rules cannot apply for the same reason: the stages
/// missing (`Released, Deployed`) and why (`Stages end at Merged.`).
pub(super) struct StageRuleGroup {
    stages: String,
    reason: String,
    /// Display names, sorted.
    projects: Vec<String>,
}

impl StageRuleGroup {
    /// `Released, Deployed: not used by 14 projects.`
    fn summary(&self) -> String {
        let n = self.projects.len();
        let noun = if n == 1 { "project" } else { "projects" };
        format!("{}: not used by {n} {noun}.", self.stages)
    }
}

/// The Health tab's "Stage rules not used" section.
pub(super) struct StageRules {
    groups: Vec<StageRuleGroup>,
    /// Hidden projects with unused stage rules, left out of the groups.
    hidden: usize,
    picker: ProjectPicker,
    /// A project is chosen (`?stage_project=`).
    filtered: bool,
}

impl StageRules {
    /// `3 hidden projects not shown`.
    fn hidden_text(&self) -> String {
        let noun = if self.hidden == 1 {
            "project"
        } else {
            "projects"
        };
        format!("{} hidden {noun} not shown", self.hidden)
    }
}

#[derive(Template)]
#[template(path = "engine.html")]
struct EnginePage {
    shell: Shell,
    now: OffsetDateTime,
    tab: &'static str,
    tabs: &'static [(&'static str, &'static str, &'static str)],
    rules: Vec<RuleOption>,
    /// Rule labels by id, for the rows (an id the registry no longer has shows as is).
    labels: std::sync::Arc<crate::delivery::engine::registry::RuleRegistry>,
    outcomes: [ActionOutcome; 4],
    /// The source filter's words.
    sources: Vec<&'static str>,
    activity: Option<ActivityView>,
    /// The Health panel, rendered (`HealthPanel`), and its window and [`stage_query`] for the
    /// refresh URL.
    health: Option<(String, &'static str, String)>,
    owners: Vec<OwnerRow>,
    registry_table: DataTable,
    /// The Registry tab's third-party registries section, rendered.
    third_party: Option<String>,
    overrides: Vec<OwnerOverride>,
    stage_rules: Option<StageRules>,
    label_permission_notice: bool,
    /// The auto-merge follow-up guard of each watched project (Health tab only).
    guards: Vec<crate::service::delivery::merge_guard::GuardView>,
    /// `delivery.auto_merge_paused` now.
    guard_paused: bool,
    guard_days: i64,
}

impl EnginePage {
    fn ago(&self, t: &OffsetDateTime) -> String {
        ago(self.now, *t)
    }

    /// `t` for a `<time datetime>`.
    fn iso(&self, t: &OffsetDateTime) -> String {
        iso(t)
    }

    fn short<'a>(&self, sha: &'a str) -> &'a str {
        &sha[..sha.len().min(7)]
    }

    fn pr(&self, k: &PrKey) -> String {
        format!("{}#{}", k.repo_path, k.number)
    }

    /// A row's reason, summarised when long (`ui::reason`).
    fn reason(&self, a: &EngineAction) -> super::reason::ReasonView {
        super::reason::ReasonView::of(a.reason.as_str())
    }

    /// A credential label, short (`App · ReyemTech`, or `App installation 7` when the
    /// installation's account is not known); the template keeps the full key behind a
    /// disclosure.
    fn credential(&self, label: &str) -> String {
        match &self.activity {
            Some(a) => a.names.short(label),
            None => super::reason::credential_short(label),
        }
    }

    fn rule_label(&self, rule: &str) -> String {
        self.labels.label_or_id(rule)
    }

    fn decision(&self, a: &EngineAction) -> String {
        match (a.decision, a.action_kind.as_deref()) {
            (DecisionKind::Action, Some(kind)) => format!("Action: {kind}"),
            (DecisionKind::Action, None) => "Action".into(),
            (DecisionKind::Skip, _) => "Skip".into(),
        }
    }

    /// A row's outcome in words, from its mode and outcome together (see [`outcome_label`]).
    fn outcome(&self, a: &EngineAction) -> &'static str {
        outcome_label(a.mode, a.outcome)
    }

    /// The outcome filter's label: `pending` covers both a recorded-only row and a live one
    /// still being retried.
    fn outcome_option(&self, o: &ActionOutcome) -> &'static str {
        match o {
            ActionOutcome::Pending => "pending or not sent",
            other => outcome_label(ActionMode::Live, *other),
        }
    }

    fn task(&self, id: &crate::domain::TaskId) -> String {
        crate::domain::short_id(*id)
    }

    fn notice_kind(&self, n: &DependencyNotice) -> &'static str {
        match n.kind {
            NoticeKind::Unblock => "unblock (freed it)",
            NoticeKind::Fyi => "fyi (no wake)",
        }
    }

    /// A notice's release page, unless the ledger cut it at its cap: a cut URL leads elsewhere.
    fn notice_url<'a>(&self, n: &'a DependencyNotice) -> Option<&'a str> {
        n.url
            .as_deref()
            .filter(|u| u.chars().count() < crate::store::REACHED_URL_MAX)
    }

    fn tab_strip(&self) -> bool {
        self.tabs.len() > 1
    }
}

/// An engine action's outcome in words. `pending` means two things: a recorded-only
/// (shadow) row that is never sent, and a live action the executor has not finished yet (the
/// send claim was busy, deferred or lost), which it retries.
pub(super) fn outcome_label(mode: ActionMode, outcome: ActionOutcome) -> &'static str {
    match (mode, outcome) {
        (ActionMode::Shadow, ActionOutcome::Pending) => "not sent (shadow)",
        (ActionMode::Live, ActionOutcome::Pending) => "pending (retrying)",
        (_, ActionOutcome::Done) => "done",
        (_, ActionOutcome::Failed) => "failed",
        (_, ActionOutcome::Skipped) => "skipped",
    }
}

async fn page(
    state: &AppState,
    session: SessionCtx,
    tab: &'static str,
    activity: Option<ActivityView>,
    health: Option<(String, &'static str, String)>,
    stage_project: Option<String>,
    third_party: Option<String>,
) -> UiResult<Response> {
    let defaults = settings::effective_or_defaults(&*state.store, None).await;
    let shell = Shell::load(state, &session, Nav::Engine).await?;
    // The rule owners sit on the Health tab, under its panel: the other tabs start with
    // their own content.
    let (owners, overrides, stage_rules, label_permission_notice) = if health.is_some() {
        let (owners, overrides) = owners(state, &defaults).await?;
        let rules = stage_rules(state, &shell, stage_project.as_deref()).await?;
        let label_permission_notice = !state
            .store
            .list_engine_actions(&EngineActionFilter {
                rule: Some("pr_labels".into()),
                outcome: Some(ActionOutcome::Failed),
                limit: 1,
                ..EngineActionFilter::default()
            })
            .await?
            .iter()
            .all(|action| action.error_class.as_deref() != Some("missing_issues_write"));
        (owners, overrides, rules, label_permission_notice)
    } else {
        (Vec::new(), Vec::new(), None, false)
    };
    let (guards, guard_paused) = if health.is_some() {
        crate::service::delivery::merge_guard::views(&*state.store, state.clock.now()).await?
    } else {
        (Vec::new(), false)
    };
    let registry_table = if tab == "registry" {
        state
            .engine_api()
            .rule_views(&defaults)
            .into_iter()
            .filter(|r| r.builtin)
            .fold(
                DataTable::new(
                    "Built-in engine rules",
                    vec![
                        Column::text("Rule"),
                        Column::mono("ID"),
                        Column::text("Description"),
                        Column::text("Settings"),
                        Column::text("Project configuration"),
                        Column::text("State"),
                    ],
                    "No built-in rules registered.",
                ),
                |table, rule| {
                    table.row(vec![
                        Cell::new(format!("{} (built-in)", rule.label)),
                        Cell::new(rule.id),
                        Cell::new(rule.description),
                        Cell::new(if rule.settings.is_empty() {
                            "None".to_owned()
                        } else {
                            rule.settings.join(", ")
                        }),
                        Cell::new(if rule.configuration.is_empty() {
                            "None"
                        } else {
                            rule.configuration
                        }),
                        Cell::new(rule.owner_label),
                    ])
                },
            )
    } else {
        DataTable::new(
            "Built-in engine rules",
            vec![Column::text("Rule")],
            "No built-in rules registered.",
        )
    };
    html(&EnginePage {
        shell,
        now: state.clock.now(),
        tab,
        tabs: ENGINE_TABS,
        rules: state
            .engine_rules
            .rules()
            .iter()
            .map(|r| RuleOption {
                id: r.id(),
                label: r.label(),
            })
            .chain([RuleOption {
                id: DEPENDENTS,
                label: "Dependents (dependency notices)",
            }])
            .collect(),
        labels: state.engine_rules.clone(),
        outcomes: OUTCOMES,
        sources: engine_api::source_words(),
        activity,
        health,
        owners,
        registry_table,
        third_party,
        overrides,
        stage_rules,
        label_permission_notice,
        guards,
        guard_paused,
        guard_days: crate::service::delivery::merge_guard::GUARD_DAYS,
    })
}

/// The Released/Deployed rules omitted for each project whose stage settings do not enable
/// them, grouped by the stages missing and why. A missing delivery row means no stages are
/// configured. Only listed projects are grouped (hidden ones are counted), unless `chosen`
/// (a project id or key) names one: then only that project. `None` when there is nothing
/// to show and no filter to clear.
async fn stage_rules(
    state: &AppState,
    shell: &Shell,
    chosen: Option<&str>,
) -> UiResult<Option<StageRules>> {
    let projects = state.store.list_projects().await?;
    let chosen = match chosen.map(str::trim).filter(|c| !c.is_empty()) {
        None => None,
        Some(c) => Some(
            projects
                .iter()
                .find(|p| p.id.to_string() == c || p.key == c)
                .map(|p| p.id)
                .ok_or(UiError::NotFound("Unknown project."))?,
        ),
    };
    let configured = state.store.list_project_delivery().await?;
    let configured: std::collections::HashMap<_, _> = configured
        .into_iter()
        .map(|delivery| (delivery.project_id, delivery))
        .collect();

    let mut groups = std::collections::BTreeMap::<(String, String), Vec<String>>::new();
    let mut hidden = 0;
    for project in &projects {
        let delivery = configured.get(&project.id);
        let missing: Vec<_> = [DeliveryStage::Released, DeliveryStage::Deployed]
            .into_iter()
            .filter(|stage| delivery.is_none_or(|d| !d.stages.contains(stage)))
            .map(DeliveryStage::label)
            .collect();
        if missing.is_empty() {
            continue;
        }
        match chosen {
            Some(id) if id != project.id => continue,
            None if !project.listed() => {
                hidden += 1;
                continue;
            }
            _ => {}
        }
        let reason = delivery
            .and_then(|d| d.last_stage())
            .map(|stage| format!("Stages end at {}.", stage.label()))
            .unwrap_or_else(|| "No delivery stages are configured.".into());
        groups
            .entry((missing.join(", "), reason))
            .or_default()
            .push(project.display_name.clone());
    }
    if groups.is_empty() && hidden == 0 && chosen.is_none() {
        return Ok(None);
    }
    let recent = super::views::recent_projects(state, shell, projects.iter()).await?;
    let picker = projects
        .iter()
        .filter(|p| p.listed() || chosen == Some(p.id))
        .fold(
            ProjectPicker::new("engine-stage-project", "stage_project", "Project")
                .with_all("All projects")
                .recent(recent),
            |picker, p| picker.option(p.id, Some(&p.key), &p.display_name, chosen == Some(p.id)),
        );
    Ok(Some(StageRules {
        groups: groups
            .into_iter()
            .map(|((stages, reason), mut projects)| {
                projects.sort();
                StageRuleGroup {
                    stages,
                    reason,
                    projects,
                }
            })
            .collect(),
        hidden,
        picker,
        filtered: chosen.is_some(),
    }))
}

/// Each rule's owner under the owner's defaults, and the projects whose own value replaces
/// them.
async fn owners(
    state: &AppState,
    defaults: &crate::settings::Effective,
) -> UiResult<(Vec<OwnerRow>, Vec<OwnerOverride>)> {
    let rows = state
        .engine_api()
        .rule_views(defaults)
        .into_iter()
        .map(|r| OwnerRow {
            id: r.id,
            label: r.label,
            word: r.owner,
            text: r.owner_label,
            why: r.why,
        })
        .collect();
    // One read of every scope's rows (cached), not one per project.
    let own: std::collections::HashMap<_, _> = state
        .store
        .all_settings()
        .await?
        .into_iter()
        .filter_map(|(scope, row)| match scope {
            crate::settings::SettingScope::Project(p) if row.key == "delivery.engine_rules" => {
                Some((p, row))
            }
            _ => None,
        })
        .collect();
    let mut overrides = Vec::new();
    for p in state.store.list_projects().await? {
        if let Some(row) = own.get(&p.id) {
            let rules = row
                .value
                .as_object()
                .map(|o| {
                    o.iter()
                        .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            overrides.push(OwnerOverride {
                project: p.display_name.clone(),
                rules: if rules.is_empty() {
                    "no rule set".into()
                } else {
                    rules
                },
            });
        }
    }
    Ok((rows, overrides))
}

async fn activity_view(state: &AppState, q: &ActivityQuery) -> UiResult<ActivityView> {
    let number = match given(&q.pr) {
        Some(pr) => Some(
            pr.trim_start_matches('#')
                .parse::<i64>()
                .map_err(|_| UiError::BadRequest("PR must be a number."))?,
        ),
        None => None,
    };
    let outcome = match given(&q.outcome) {
        Some(o) => Some(o.parse::<ActionOutcome>().map_err(|_| {
            UiError::BadRequest("Outcome must be pending, done, failed or skipped.")
        })?),
        None => None,
    };
    let source = given(&q.source);
    if source
        .as_deref()
        .is_some_and(|w| !engine_api::source_words().contains(&w))
    {
        return Err(UiError::BadRequest("Unknown source."));
    }
    let rule = given(&q.rule);
    let dependents = rule.as_deref() == Some(DEPENDENTS);
    if rule
        .as_deref()
        .is_some_and(|r| r != DEPENDENTS && state.engine_rules.get(r).is_none())
    {
        return Err(UiError::BadRequest("Unknown rule."));
    }
    let filter = EngineActionFilter {
        repo_path: given(&q.repo).map(|r| r.to_ascii_lowercase()),
        number,
        rule: rule.clone(),
        outcome,
        credential: given(&q.credential),
        source: source.clone(),
        include_terminal_skips: q.include_terminal_skips,
        limit: ENGINE_LIST_MAX,
        ..EngineActionFilter::default()
    };
    let mut rows = if dependents {
        Vec::new()
    } else {
        state.store.list_engine_actions(&filter).await?
    };
    let mut capped = rows.len() as u32 >= ENGINE_LIST_MAX;
    rows.retain(|row| {
        !(row.rule == "pr_labels"
            && ((row.outcome == ActionOutcome::Skipped
                && row.reason == "Axle labels already match the desired set")
                || (row.decision == DecisionKind::Skip
                    && row.outcome == ActionOutcome::Skipped
                    && row.reason == "the desired Axle labels are unchanged")))
    });
    if rows.len() as u32 > ENGINE_ACTIONS_LIMIT {
        capped = true;
        rows.truncate(ENGINE_ACTIONS_LIMIT as usize);
    }
    let repos = super::options::repo_choices(&given(&q.repo).unwrap_or_default());
    let labels: Vec<&str> = rows
        .iter()
        .filter_map(|r| r.credential.as_deref())
        .collect();
    let names = super::reason::InstallationNames::load(state, &labels).await;
    // Notices have no repository, PR, outcome, credential or source: any of those hides them.
    let notices = if (rule.is_none() || dependents)
        && [&filter.repo_path, &filter.credential, &filter.source]
            .iter()
            .all(|f| f.is_none())
        && number.is_none()
        && outcome.is_none()
    {
        Some(state.store.recent_notices(NOTICES_MAX).await?)
    } else {
        None
    };
    Ok(ActivityView {
        names,
        notices,
        repos,
        capped,
        filters: ActivityFilters {
            repo: given(&q.repo).unwrap_or_default(),
            pr: number.map(|n| n.to_string()).unwrap_or_default(),
            rule: rule.unwrap_or_default(),
            outcome: outcome.map(|o| o.as_str().to_string()).unwrap_or_default(),
            credential: given(&q.credential).unwrap_or_default(),
            source: source.unwrap_or_default(),
            include_terminal_skips: q.include_terminal_skips,
        },
        rows,
    })
}

/// `/ui/engine` (and `/ui/engine/health`): the Health tab.
pub(super) async fn engine_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<HealthQuery>,
) -> UiResult<Response> {
    let window = health_window(&q)?;
    let panel = health_panel_html(&state, window, &q).await?;
    page(
        &state,
        session,
        "health",
        None,
        Some((panel, window.as_str(), stage_query(&q))),
        q.stage_project,
        None,
    )
    .await
}

/// The read-only Registry tab: built-in delivery rules and their configuration metadata.
pub(super) async fn registry_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<super::registry::Filter>,
) -> UiResult<Response> {
    let third_party = super::registry::section(&state, &session, q).await?;
    page(
        &state,
        session,
        "registry",
        None,
        None,
        None,
        Some(third_party),
    )
    .await
}

/// `/ui/engine/health/panel`: the Health tab's panel alone, for the live refresh.
pub(super) async fn health_panel(
    State(state): State<AppState>,
    Query(q): Query<HealthQuery>,
) -> UiResult<Response> {
    let window = health_window(&q)?;
    let body = health_panel_html(&state, window, &q).await?;
    Ok(axum::response::Html(body).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HealthQuery {
    window: Option<String>,
    /// The "Stage rules not used" section's project (an id or key).
    stage_project: Option<String>,
}

/// `&stage_project=…` when the section is filtered, for the Health tab's own links, so
/// changing the window keeps the filter.
fn stage_query(q: &HealthQuery) -> String {
    given(&q.stage_project)
        .and_then(|p| serde_urlencoded::to_string([("stage_project", p)]).ok())
        .map(|p| format!("&{p}"))
        .unwrap_or_default()
}

fn health_window(q: &HealthQuery) -> UiResult<HealthWindow> {
    match given(&q.window) {
        None => Ok(HealthWindow::default()),
        Some(w) => {
            HealthWindow::parse(&w).ok_or(UiError::BadRequest("Window must be 1h, 24h or 7d."))
        }
    }
}

async fn health_panel_html(
    state: &AppState,
    window: HealthWindow,
    q: &HealthQuery,
) -> UiResult<String> {
    let h = state.engine_api().health(window).await;
    let app_settings = state.app_drift.summary().map(|(_, missing)| match missing {
        0 => "in sync".to_string(),
        n => format!("{n} missing"),
    });
    // What this viewer can act on, as the Needs you cards list it (`service::github_app_checklist`).
    let app_checklist = match state.app_drift.drift() {
        Some(d) => {
            use super::github_app::{audience, audience_checklist, bound_installations};
            let bound = if d.report.installations.is_empty() {
                Vec::new()
            } else {
                bound_installations(&*state.store, &state.config.github.api_url).await
            };
            let list = audience_checklist(
                &d.report,
                &audience(&d.report, state.instance_admin, &bound),
            );
            (!list.groups.is_empty()).then_some(list)
        }
        None => None,
    };
    let labels: Vec<&str> = h
        .runtime
        .iter()
        .flat_map(|rt| rt.budgets.iter().map(|b| b.credential.as_str()))
        .collect();
    let names = super::reason::InstallationNames::load(state, &labels).await;
    Ok(HealthPanel {
        h,
        embeddings: crate::service::embeddings::status_line(&*state.store).await,
        app_settings,
        app_checklist,
        names,
        stage_query: stage_query(q),
    }
    .render()?)
}

/// The Settings row of `delivery.github_budget_percent` in the owner's defaults.
const BUDGET_SETTING_HREF: &str = "/ui/settings?scope=user#setting-delivery.github_budget_percent";

/// The Health tab's panel. Figures from memory (start, reconcile, budget) say "this
/// server"; every time shows its age.
#[derive(Template)]
#[template(path = "_engine_health.html")]
struct HealthPanel {
    h: EngineHealth,
    /// The findings embeddings provider's state (`service::embeddings::status_line`).
    embeddings: String,
    /// The GitHub App's settings against the manifest (`service::github_app_sync`): "in
    /// sync" or "N missing"; `None` before the server checked an App.
    app_settings: Option<String>,
    /// The missing settings this viewer can act on, grouped by where (`service::github_app_checklist`).
    app_checklist: Option<super::github_app::AppChecklist>,
    /// The budgets' App installations' accounts, read once for the panel.
    names: super::reason::InstallationNames,
    /// [`stage_query`], kept on the window links.
    stage_query: String,
}

/// `90s`, `10m`, `2h`.
fn every(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// `in 4m`; `due now` when `t` is not after `now`.
fn until(now: OffsetDateTime, t: OffsetDateTime) -> String {
    let secs = (t - now).whole_seconds();
    match secs {
        s if s <= 0 => "due now".to_string(),
        s if s < 60 => format!("in {s}s"),
        s if s < 3600 => format!("in {}m", (s + 59) / 60),
        s if s < 86_400 => format!("in {}h", s / 3600),
        s => format!("in {}d", s / 86_400),
    }
}

/// `0.3s`, `1m 4s`.
fn took(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 60_000 {
        format!("{}.{}s", ms / 1000, (ms % 1000) / 100)
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

impl HealthPanel {
    /// A budget's credential: the installation's account with `App installation 7` beside
    /// it; the template keeps the full key behind a disclosure.
    fn credential(&self, b: &CredentialBudget) -> super::reason::CredentialName {
        self.names.name(&b.credential)
    }

    fn ago(&self, t: &OffsetDateTime) -> String {
        ago(self.h.now, *t)
    }

    /// `t` for a `<time datetime>`.
    fn iso(&self, t: &OffsetDateTime) -> String {
        iso(t)
    }

    fn until(&self, t: &OffsetDateTime) -> String {
        until(self.h.now, *t)
    }

    fn took(&self, ms: &i64) -> String {
        took(*ms)
    }

    fn every(&self) -> String {
        every(self.h.reconcile.effective)
    }

    fn configured_every(&self) -> String {
        every(self.h.reconcile.configured)
    }

    fn off(&self) -> bool {
        self.h.mode == EngineMode::Off
    }

    /// Running here or on the leader.
    fn running(&self) -> bool {
        self.h.mode.running()
    }

    /// The leader's last pass could not be read: neither running nor not.
    fn unknown(&self) -> bool {
        self.h.mode == EngineMode::Unknown
    }

    /// Not running, no engine in this process and nothing stored: only the status and how
    /// to turn it on.
    fn bare(&self) -> bool {
        !self.running() && self.h.runtime.is_none() && !self.h.has_stored()
    }

    fn mode_text(&self) -> String {
        match &self.h.mode {
            EngineMode::Off => {
                "Off here: this process has no GitHub credential; no engine pass recorded".into()
            }
            EngineMode::Running(p) => format!(
                "Running on {} ({}), last pass {} · acts for every applicable delivery rule",
                p.host,
                p.role,
                self.ago(&p.at)
            ),
            EngineMode::Stale(p) => format!(
                "No engine pass since {} (expected every {}s; last on {} ({}))",
                self.ago(&p.at),
                self.h.reconcile.effective.as_secs(),
                p.host,
                p.role
            ),
            EngineMode::NoPass => "No engine pass recorded yet".into(),
            EngineMode::Unknown => "Unknown: could not read the last engine pass".into(),
        }
    }

    /// The last pass is too old: the status line carries a `stale` chip.
    fn stale(&self) -> bool {
        matches!(self.h.mode, EngineMode::Stale(_))
    }

    fn webhooks_text(&self) -> &'static str {
        match self.h.reconcile.webhooks_healthy {
            Some(true) => "webhooks healthy",
            Some(false) => "webhooks not healthy, so no longer than AXL_GITHUB_POLL_SECS",
            None => "webhook health unknown",
        }
    }

    fn next_reconcile(&self) -> Option<String> {
        self.h.next_reconcile().map(|t| self.until(&t))
    }

    fn windows(&self) -> [HealthWindow; 3] {
        HealthWindow::ALL
    }

    fn is_window(&self, w: &HealthWindow) -> bool {
        *w == self.h.window
    }

    fn state_chip(&self, s: &QueueState) -> &'static str {
        s.chip()
    }

    /// When a queue row runs next, in words.
    fn when(&self, r: &QueueRow) -> String {
        match (r.state, r.lease_until) {
            (QueueState::Leased, Some(u)) => format!("lease ends {}", self.until(&u)),
            (QueueState::LeaseExpired, Some(u)) => format!("lease ran out {}", self.ago(&u)),
            _ => self.until(&r.not_before),
        }
    }

    fn note_text(&self, r: &RepoRow) -> String {
        match &r.note {
            RepoNote::None => String::new(),
            RepoNote::Never => "waiting for the first reconcile".into(),
            RepoNote::Truncated => "more open PRs than one pass reads; rotating".into(),
            RepoNote::Failed(_) => "the last observe failed".into(),
            RepoNote::NoLongerRead => {
                "no longer read (no stages, GitHub off or another host)".into()
            }
        }
    }

    fn note_chip(&self, r: &RepoRow) -> Option<(&'static str, String)> {
        match &r.note {
            RepoNote::Truncated => Some(("truncated", "truncated".into())),
            RepoNote::Failed(class) => Some(("failed", class.clone())),
            RepoNote::NoLongerRead => Some(("quiet", "not read".into())),
            RepoNote::Never => Some(("quiet", "never".into())),
            RepoNote::None => None,
        }
    }

    fn api_label(&self, s: &ShareView) -> &'static str {
        match s.api {
            "graphql" => "GraphQL",
            "rest" => "REST",
            other => other,
        }
    }

    fn window_reset(&self, s: &ShareView) -> String {
        match s.window_reset {
            None => "not known yet".into(),
            Some(t) if t <= self.h.now => "ended; renews on the next request".into(),
            Some(t) => self.until(&t),
        }
    }

    fn share_text(&self, s: &ShareView) -> String {
        match (s.share, s.window_start) {
            (Some(share), Some(start)) => format!("{share} ({}% of {start})", s.percent),
            _ => format!("{}% of a window not known yet", s.percent),
        }
    }

    /// What webhook, rule and manual work spent, and what background reads (reconcile and
    /// a repository pass's secondary reads) spent, with where those stop.
    fn by_class(&self, s: &ShareView) -> String {
        let priority = s.spent.saturating_sub(s.spent_background);
        let cap = s
            .background_cap()
            .map_or_else(|| "75%".to_string(), |c| c.to_string());
        format!(
            "{priority} webhook, rule and manual · {} reconcile and secondary (stops at {cap})",
            s.spent_background
        )
    }

    /// The share above the background cap still free for webhook, rule and manual work.
    fn reserve_left(&self, s: &ShareView) -> String {
        match (s.reserve_left(), s.window_reset) {
            (Some(_), Some(t)) if t <= self.h.now => "renews".into(),
            (Some(n), _) => n.to_string(),
            (None, _) => "none".into(),
        }
    }

    fn left(&self, s: &ShareView) -> String {
        match (s.share, s.window_reset) {
            (Some(_), Some(t)) if t <= self.h.now => "renews".into(),
            (Some(share), _) => share
                .saturating_sub(s.spent.saturating_add(s.reserved))
                .to_string(),
            (None, _) => "none".into(),
        }
    }

    /// Where a credential's `delivery.github_budget_percent` comes from, in words, and the
    /// Settings row that sets it.
    fn setting(&self, b: &CredentialBudget) -> Option<(String, String)> {
        use crate::delivery::engine::budget::PercentSource;
        let p = b.setting.as_ref()?;
        Some(match &p.source {
            PercentSource::Default => (
                format!("built-in default, {}%", p.percent),
                BUDGET_SETTING_HREF.to_string(),
            ),
            PercentSource::Workspace => (
                format!("your defaults (workspace), {}%", p.percent),
                BUDGET_SETTING_HREF.to_string(),
            ),
            PercentSource::Project { id, repo } => (
                format!("project {repo}, {}%", p.percent),
                format!("/ui/settings?scope={id}#setting-{}", budget::KEY),
            ),
        })
    }

    /// Where a capped repo's note links: the Budget table, whose "Percent set by" names and
    /// links the setting that caps each credential (a project's override or your defaults);
    /// your defaults' row when this server shows no budgets.
    fn budget_href(&self) -> &'static str {
        match &self.h.runtime {
            Some(rt) if !rt.budgets.is_empty() => "#engine-budget",
            _ => BUDGET_SETTING_HREF,
        }
    }

    /// The repo's last observe stopped at the engine's budget share.
    fn budget_capped(&self, r: &RepoRow) -> bool {
        matches!(&r.note, RepoNote::Failed(class) if class == "budget_capped")
    }

    /// The credential's REST answers GitHub sent as 304 Not Modified, out of the conditional
    /// requests it was asked: `3 of 10 conditional (30%)`.
    fn free_answers(&self, b: &CredentialBudget) -> String {
        match b.conditional {
            0 => "none asked yet".into(),
            n => format!(
                "{} of {n} conditional ({}%)",
                b.free_answers,
                b.free_answers * 100 / n
            ),
        }
    }

    fn backoff(&self, b: &CredentialBudget) -> Option<(&'static str, String)> {
        b.backoff.map(|(class, until)| (class, self.until(&until)))
    }
}

pub(super) async fn activity_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<ActivityQuery>,
) -> UiResult<Response> {
    let view = activity_view(&state, &q).await?;
    page(&state, session, "activity", Some(view), None, None, None).await
}

/// `GET /ui/engine/shadow`: the removed Shadow tab. Its rows (an embedder's recorded-only
/// rules) show on Activity; its filters (`verdict`, …) have no Activity equivalent, so the
/// query is dropped.
pub(super) async fn shadow_redirect() -> Response {
    Redirect::permanent("/ui/engine/activity").into_response()
}

fn iso(t: &OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}
