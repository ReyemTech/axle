//! The Engine page (`/ui/engine`): whether the delivery engine runs and how it is doing
//! (Health), what it decided (Activity) and how its decisions compare with the GitHub
//! poller's (Shadow). Read-only. Each tab is one entry of [`ENGINE_TABS`]; the page reads
//! `state.store`, which is bound to the viewer's scope, and `state.engine`, this process's
//! runtime for that scope.

use super::components::{Nav, PickerOptions, Shell};
use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::views::{UiError, UiResult, ago, html};
use crate::delivery::engine::status::{CredentialBudget, ShareView};
use crate::http::AppState;
use crate::service::engine_health::{
    EngineHealth, EngineMode, HealthWindow, QueueRow, QueueState, RepoNote, RepoRow, health,
};
use crate::service::settings;
use crate::store::{
    ActionOutcome, DecisionKind, ENGINE_ACTIONS_LIMIT, EngineAction, EngineActionFilter, PrKey,
    ShadowCounts, ShadowDiff, ShadowDiffFilter, ShadowVerdict,
};

/// The Engine page's tabs: (id, label, href). The first is what `/ui/engine` shows.
pub(super) const ENGINE_TABS: &[(&str, &str, &str)] = &[
    ("health", "Health", "/ui/engine"),
    ("activity", "Activity", "/ui/engine/activity"),
    ("shadow", "Shadow", "/ui/engine/shadow"),
];

const OUTCOMES: [ActionOutcome; 4] = [
    ActionOutcome::Pending,
    ActionOutcome::Done,
    ActionOutcome::Failed,
    ActionOutcome::Skipped,
];

const VERDICTS: [ShadowVerdict; 4] = [
    ShadowVerdict::Match,
    ShadowVerdict::Mismatch,
    ShadowVerdict::EngineOnly,
    ShadowVerdict::OldOnly,
];

#[derive(Debug, Default, Deserialize)]
pub(super) struct ActivityQuery {
    repo: Option<String>,
    pr: Option<String>,
    rule: Option<String>,
    outcome: Option<String>,
    credential: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ShadowQuery {
    verdict: Option<String>,
    repo: Option<String>,
    rule: Option<String>,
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
}

pub(super) struct ActivityView {
    filters: ActivityFilters,
    /// The repository picker's first options (it searches `/ui/options/repos`).
    repos: PickerOptions,
    rows: Vec<EngineAction>,
    capped: bool,
}

pub(super) struct ShadowView {
    verdict: String,
    repo: String,
    rule: String,
    counts: ShadowCounts,
    rows: Vec<ShadowDiff>,
    capped: bool,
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
    /// `poller`, `shadow` or `engine`.
    word: &'static str,
    /// The owner in words (`Engine acts, poller skips`).
    text: &'static str,
    why: String,
}

/// A project whose own `delivery.engine_rules` replaces the defaults'.
pub(super) struct OwnerOverride {
    project: String,
    rules: String,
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
    verdicts: [ShadowVerdict; 4],
    activity: Option<ActivityView>,
    shadow: Option<ShadowView>,
    /// The Health panel, rendered (`HealthPanel`), and its window for the refresh URL.
    health: Option<(String, &'static str)>,
    owners: Vec<OwnerRow>,
    overrides: Vec<OwnerOverride>,
    /// The kill switch is on.
    forced: bool,
}

impl EnginePage {
    fn ago(&self, t: &OffsetDateTime) -> String {
        ago(self.now, *t)
    }

    fn short<'a>(&self, sha: &'a str) -> &'a str {
        &sha[..sha.len().min(7)]
    }

    fn pr(&self, k: &PrKey) -> String {
        format!("{}#{}", k.repo_path, k.number)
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

    /// The outcome in words: a shadow action that was not sent says so.
    fn outcome(&self, o: &ActionOutcome) -> &'static str {
        match o {
            ActionOutcome::Pending => "not sent (shadow)",
            ActionOutcome::Done => "done",
            ActionOutcome::Failed => "failed",
            ActionOutcome::Skipped => "skipped",
        }
    }

    fn verdict_label(&self, v: &ShadowVerdict) -> &'static str {
        match v {
            ShadowVerdict::Match => "match",
            ShadowVerdict::EngineOnly => "engine only",
            ShadowVerdict::OldOnly => "old only",
            ShadowVerdict::Mismatch => "both acted, differently",
        }
    }

    fn decision_word(&self, d: &DecisionKind) -> &'static str {
        match d {
            DecisionKind::Action => "Action",
            DecisionKind::Skip => "Skip",
        }
    }

    fn tab_strip(&self) -> bool {
        self.tabs.len() > 1
    }
}

async fn page(
    state: &AppState,
    session: SessionCtx,
    tab: &'static str,
    activity: Option<ActivityView>,
    shadow: Option<ShadowView>,
    health: Option<(String, &'static str)>,
) -> UiResult<Response> {
    let defaults = settings::effective_or_defaults(&*state.store, None).await;
    // The rule owners sit on the Health tab, under its panel: the other tabs start with
    // their own content.
    let (owners, overrides) = if health.is_some() {
        owners(state, &defaults).await?
    } else {
        (Vec::new(), Vec::new())
    };
    html(&EnginePage {
        shell: Shell::load(state, &session, Nav::Engine).await?,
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
            .collect(),
        labels: state.engine_rules.clone(),
        outcomes: OUTCOMES,
        verdicts: VERDICTS,
        activity,
        shadow,
        health,
        owners,
        overrides,
        forced: state.delivery.cutover().force_poller(),
    })
}

/// Each rule's owner under the owner's defaults, and the projects whose own value replaces
/// them.
async fn owners(
    state: &AppState,
    defaults: &crate::settings::Effective,
) -> UiResult<(Vec<OwnerRow>, Vec<OwnerOverride>)> {
    let cutover = state.delivery.cutover();
    let rows = state
        .engine_rules
        .rules()
        .iter()
        .map(|r| {
            let o = cutover.owner(defaults, r.id());
            OwnerRow {
                id: r.id(),
                label: r.label(),
                word: o.as_str(),
                text: o.label(),
                why: cutover.why(defaults, r.id()),
            }
        })
        .collect();
    let mut overrides = Vec::new();
    for p in state.store.list_projects().await? {
        let own = state
            .store
            .list_settings(crate::settings::SettingScope::Project(p.id))
            .await?;
        if let Some(row) = own.iter().find(|r| r.key == "delivery.engine_rules") {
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
                    "every rule on the poller".into()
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
    let rule = given(&q.rule);
    if rule
        .as_deref()
        .is_some_and(|r| state.engine_rules.get(r).is_none())
    {
        return Err(UiError::BadRequest("Unknown rule."));
    }
    let filter = EngineActionFilter {
        repo_path: given(&q.repo).map(|r| r.to_ascii_lowercase()),
        number,
        rule: rule.clone(),
        outcome,
        credential: given(&q.credential),
        limit: ENGINE_ACTIONS_LIMIT,
        ..EngineActionFilter::default()
    };
    let rows = state.store.list_engine_actions(&filter).await?;
    let repos = super::options::repo_choices(state, &given(&q.repo).unwrap_or_default()).await?;
    Ok(ActivityView {
        repos,
        capped: rows.len() as u32 >= ENGINE_ACTIONS_LIMIT,
        filters: ActivityFilters {
            repo: given(&q.repo).unwrap_or_default(),
            pr: number.map(|n| n.to_string()).unwrap_or_default(),
            rule: rule.unwrap_or_default(),
            outcome: outcome.map(|o| o.as_str().to_string()).unwrap_or_default(),
            credential: given(&q.credential).unwrap_or_default(),
        },
        rows,
    })
}

async fn shadow_view(state: &AppState, q: &ShadowQuery) -> UiResult<ShadowView> {
    let verdict = match given(&q.verdict) {
        Some(v) => Some(v.parse::<ShadowVerdict>().map_err(|_| {
            UiError::BadRequest("Verdict must be match, mismatch, engine_only or old_only.")
        })?),
        None => None,
    };
    let rule = given(&q.rule);
    if rule
        .as_deref()
        .is_some_and(|r| state.engine_rules.get(r).is_none())
    {
        return Err(UiError::BadRequest("Unknown rule."));
    }
    let rows = state
        .store
        .list_shadow_diffs(&ShadowDiffFilter {
            verdict,
            repo_path: given(&q.repo).map(|r| r.to_ascii_lowercase()),
            rule: rule.clone(),
            limit: ENGINE_ACTIONS_LIMIT,
        })
        .await?;
    Ok(ShadowView {
        verdict: verdict.map(|v| v.as_str().to_string()).unwrap_or_default(),
        repo: given(&q.repo).unwrap_or_default(),
        rule: rule.unwrap_or_default(),
        counts: state.store.shadow_diff_counts().await?,
        capped: rows.len() as u32 >= ENGINE_ACTIONS_LIMIT,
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
    let panel = health_panel_html(&state, window).await?;
    page(
        &state,
        session,
        "health",
        None,
        None,
        Some((panel, window.as_str())),
    )
    .await
}

/// `/ui/engine/health/panel`: the Health tab's panel alone, for the live refresh.
pub(super) async fn health_panel(
    State(state): State<AppState>,
    Query(q): Query<HealthQuery>,
) -> UiResult<Response> {
    let window = health_window(&q)?;
    let body = health_panel_html(&state, window).await?;
    Ok(axum::response::Html(body).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HealthQuery {
    window: Option<String>,
}

fn health_window(q: &HealthQuery) -> UiResult<HealthWindow> {
    match given(&q.window) {
        None => Ok(HealthWindow::default()),
        Some(w) => {
            HealthWindow::parse(&w).ok_or(UiError::BadRequest("Window must be 1h, 24h or 7d."))
        }
    }
}

async fn health_panel_html(state: &AppState, window: HealthWindow) -> UiResult<String> {
    let h = health(
        &*state.store,
        &state.config,
        state.github.is_some(),
        &state.engine,
        window,
        state.clock.now(),
    )
    .await;
    let acting = if h.mode == EngineMode::Running {
        engine_acts(state).await
    } else {
        Some(false)
    };
    let app_settings = state.app_drift.summary().map(|(_, missing)| match missing {
        0 => "in sync".to_string(),
        n => format!("{n} missing (run axl github app sync)"),
    });
    Ok(HealthPanel {
        h,
        acting,
        app_settings,
    }
    .render()?)
}

/// Whether the engine acts for any rule: one set to engine in the owner's defaults or in a
/// project's own value, unless the kill switch is on. `None`: the settings could not be read.
async fn engine_acts(state: &AppState) -> Option<bool> {
    if state.delivery.cutover().force_poller() {
        return Some(false);
    }
    let defaults = settings::effective_or_defaults(&*state.store, None).await;
    let (rows, overrides) = owners(state, &defaults).await.ok()?;
    Some(
        rows.iter().any(|r| r.word == "engine")
            || overrides.iter().any(|o| o.rules.contains("=engine")),
    )
}

/// The Health tab's panel. Figures from memory (start, reconcile, budget) say "this
/// server"; every time shows its age.
#[derive(Template)]
#[template(path = "_engine_health.html")]
struct HealthPanel {
    h: EngineHealth,
    /// While it runs: whether it acts for any rule (`None`: unknown).
    acting: Option<bool>,
    /// The GitHub App's settings against the manifest (`service::github_app_sync`): "in
    /// sync" or "N missing"; `None` before the server checked an App.
    app_settings: Option<String>,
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
    fn ago(&self, t: &OffsetDateTime) -> String {
        ago(self.h.now, *t)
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

    fn running(&self) -> bool {
        self.h.mode == EngineMode::Running
    }

    /// Off, or on and not running here, with nothing stored: only the status and how to
    /// turn it on.
    fn bare(&self) -> bool {
        !self.running() && !self.h.has_stored()
    }

    fn mode_text(&self) -> String {
        match &self.h.mode {
            EngineMode::Off => "off".into(),
            EngineMode::NotRunning { reason } => format!("on, not running: {reason}"),
            EngineMode::Running => match self.acting {
                Some(false) => "shadow · reading only".into(),
                Some(true) => "running · acts for the rules set to engine, records the rest".into(),
                None => "running (rule owners unavailable)".into(),
            },
        }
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

    fn left(&self, s: &ShareView) -> String {
        match (s.share, s.window_reset) {
            (Some(_), Some(t)) if t <= self.h.now => "renews".into(),
            (Some(share), _) => share
                .saturating_sub(s.spent.saturating_add(s.reserved))
                .to_string(),
            (None, _) => "none".into(),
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
    page(&state, session, "activity", Some(view), None, None).await
}

pub(super) async fn shadow_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<ShadowQuery>,
) -> UiResult<Response> {
    let view = shadow_view(&state, &q).await?;
    page(&state, session, "shadow", None, Some(view), None).await
}
