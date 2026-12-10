//! The Engine page (`/ui/engine`): what the delivery engine decided and how its decisions
//! compare with the GitHub poller's. Read-only. Each tab is one entry of [`ENGINE_TABS`];
//! the page reads `state.store`, which is bound to the viewer's scope.

use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::views::{Pulse, UiError, UiResult, ago, html};
use crate::http::AppState;
use crate::service::settings;
use crate::store::{
    ActionOutcome, DecisionKind, ENGINE_ACTIONS_LIMIT, EngineAction, EngineActionFilter, PrKey,
    ShadowCounts, ShadowDiff, ShadowDiffFilter, ShadowVerdict,
};

/// The Engine page's tabs: (id, label, href). The first is what `/ui/engine` shows.
pub(super) const ENGINE_TABS: &[(&str, &str, &str)] = &[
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

#[derive(Template)]
#[template(path = "engine.html")]
struct EnginePage {
    csrf: Option<String>,
    notice: Option<&'static str>,
    logout: bool,
    pulse: Option<Pulse>,
    nav: &'static str,
    theme: &'static str,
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
) -> UiResult<Response> {
    let theme = settings::effective_or_defaults(&*state.store, None)
        .await
        .theme();
    html(&EnginePage {
        csrf: Some(session.csrf),
        notice: session.notice,
        logout: session.logout,
        pulse: None,
        nav: "engine",
        theme,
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
    })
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
    Ok(ActivityView {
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

/// `/ui/engine`: the first tab.
pub(super) async fn engine_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<ActivityQuery>,
) -> UiResult<Response> {
    let view = activity_view(&state, &q).await?;
    page(&state, session, "activity", Some(view), None).await
}

pub(super) async fn activity_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<ActivityQuery>,
) -> UiResult<Response> {
    let view = activity_view(&state, &q).await?;
    page(&state, session, "activity", Some(view), None).await
}

pub(super) async fn shadow_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<ShadowQuery>,
) -> UiResult<Response> {
    let view = shadow_view(&state, &q).await?;
    page(&state, session, "shadow", None, Some(view)).await
}
