//! The Engine page's Health tab: whether the delivery engine runs, its reconcile timing, the
//! work queue, per-repo observe results, failures by class over a window and each credential
//! lane's budget use. It joins what the scope's store holds (`engine_work`, `pr_snapshots`,
//! `engine_observations`, the webhook health) with what this process knows
//! (`EngineRuntime`). Each section reads on its own, so one failed read shows as that
//! section's error and leaves the others.

use std::collections::BTreeMap;
use std::time::Duration;

use time::OffsetDateTime;

use crate::config::ServerConfig;
use crate::delivery::engine::github::github_host;
use crate::delivery::engine::model::ForgeKind;
use crate::delivery::engine::queue::qualifying_repos;
use crate::delivery::engine::status::{EngineRuntime, RuntimeView};
use crate::service::forge_webhooks;
use crate::store::{
    EngineObservation, EnginePass, EngineWork, ObserveOutcome, REPO_WORK, Store, WorkOrigin,
    WorkReason, WorkState,
};

/// The most queue rows the page lists.
pub const ENGINE_QUEUE_LIMIT: u32 = 200;

/// The failure window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HealthWindow {
    Hour,
    #[default]
    Day,
    Week,
}

impl HealthWindow {
    pub const ALL: [HealthWindow; 3] = [Self::Hour, Self::Day, Self::Week];

    /// `1h`, `24h` or `7d`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "1h" => Some(Self::Hour),
            "24h" => Some(Self::Day),
            "7d" => Some(Self::Week),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::Day => "24h",
            Self::Week => "7d",
        }
    }

    pub fn duration(self) -> time::Duration {
        match self {
            Self::Hour => time::Duration::hours(1),
            Self::Day => time::Duration::hours(24),
            Self::Week => time::Duration::days(7),
        }
    }

    /// `last hour`, `last 24 hours`, `last 7 days`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Hour => "last hour",
            Self::Day => "last 24 hours",
            Self::Week => "last 7 days",
        }
    }

    /// The segmented control's text.
    pub fn title(self) -> &'static str {
        match self {
            Self::Hour => "Last hour",
            Self::Day => "Last 24 hours",
            Self::Week => "Last 7 days",
        }
    }
}

/// Whether a delivery engine runs anywhere in this deployment, from the reconcile pass the
/// engine stores (`Store::last_engine_pass`): every server, web or worker, leader or not,
/// gives the same answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineMode {
    /// No engine pass recorded, and this process has no GitHub credential.
    Off,
    /// An engine stored a pass within `FRESH_PASSES` configured reconcile intervals.
    Running(EnginePass),
    /// The last stored pass is older than that.
    Stale(EnginePass),
    /// No engine ever stored a pass.
    NoPass,
    /// The last pass could not be read.
    Unknown,
}

impl EngineMode {
    pub fn running(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

/// How many configured reconcile intervals (`AXL_ENGINE_RECONCILE_SECS`) the last pass may
/// be old and still count as running. The configured interval is the longest: a reconcile
/// scheduled while webhooks were healthy is not moved up when they turn unhealthy.
pub const FRESH_PASSES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueState {
    Queued,
    Leased,
    Retrying,
    /// Leased, but the lease ran out: the worker died or stalled; the next claim takes it.
    LeaseExpired,
}

impl QueueState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Leased => "leased",
            Self::Retrying => "retrying",
            Self::LeaseExpired => "lease expired",
        }
    }

    /// The chip style (`data-chip`).
    pub fn chip(self) -> &'static str {
        match self {
            Self::Queued | Self::Leased => "quiet",
            Self::Retrying => "retrying",
            Self::LeaseExpired => "lease-expired",
        }
    }

    fn of(w: &EngineWork, now: OffsetDateTime) -> Self {
        match w.state {
            WorkState::Leased if w.lease_until.is_some_and(|u| u > now) => Self::Leased,
            WorkState::Leased => Self::LeaseExpired,
            WorkState::Queued if w.attempts > 0 => Self::Retrying,
            WorkState::Queued => Self::Queued,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRow {
    /// `acme/web` or `acme/web #7`.
    pub target: String,
    /// The PR on github.com, for a PR item there.
    pub pr_url: Option<String>,
    pub reason: WorkReason,
    /// What queued it (claimed by its priority), and that origin's detail.
    pub origin: WorkOrigin,
    pub origin_detail: Option<String>,
    pub state: QueueState,
    pub attempts: i64,
    pub not_before: OffsetDateTime,
    pub lease_until: Option<OffsetDateTime>,
    pub error_class: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueCounts {
    pub queued: usize,
    pub leased: usize,
    pub retrying: usize,
    pub lease_expired: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueView {
    pub rows: Vec<QueueRow>,
    pub counts: QueueCounts,
    /// The list stopped at `ENGINE_QUEUE_LIMIT`; the counts are of the rows listed.
    pub capped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoNote {
    None,
    /// Qualifies, never observed.
    Never,
    /// More open PRs than one pass reads; the next passes rotate through them.
    Truncated,
    /// The last observe failed with this class.
    Failed(String),
    /// No longer qualifies (no stages, GitHub off, or another host), but rows remain.
    NoLongerRead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRow {
    pub repo: String,
    pub last: Option<EngineObservation>,
    pub snapshots_open: i64,
    pub snapshots_total: i64,
    pub note: RepoNote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureView {
    /// All observes in the window.
    pub observes: i64,
    /// Failed observes by class, most first; a missing class reads `unknown`.
    pub failures: Vec<(String, i64)>,
    /// All observes by origin, most first; rows from before origins were recorded read
    /// `not recorded`.
    pub by_origin: Vec<(String, i64)>,
}

impl FailureView {
    pub fn failed(&self) -> i64 {
        self.failures.iter().map(|(_, n)| n).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRemovalReasonCount {
    pub reason: String,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRemovalView {
    /// Counts by the forge's structured dequeue reason, most frequent first.
    pub reasons: Vec<QueueRemovalReasonCount>,
    pub total: i64,
}

/// The scope's webhook health and the reconcile interval it gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileView {
    /// `AXL_ENGINE_RECONCILE_SECS`.
    pub configured: Duration,
    /// What the engine uses now: `configured` while webhooks are healthy, else at most
    /// `AXL_GITHUB_POLL_SECS`.
    pub effective: Duration,
    /// `None` when the webhook health could not be read (the engine then counts them as not
    /// healthy).
    pub webhooks_healthy: Option<bool>,
    pub last_webhook: Option<OffsetDateTime>,
}

/// A section that read, or the reason it did not.
pub type Section<T> = Result<T, &'static str>;

#[derive(Debug, Clone)]
pub struct EngineHealth {
    pub now: OffsetDateTime,
    pub mode: EngineMode,
    /// This server's `AXL_ROLE` (`web`, `worker` or `all`): which process the page came from.
    pub role: &'static str,
    pub reconcile: ReconcileView,
    pub retention_days: u32,
    /// This process's view; `None` when the engine does not run here.
    pub runtime: Option<RuntimeView>,
    pub queue: Section<QueueView>,
    pub repos: Section<Vec<RepoRow>>,
    pub window: HealthWindow,
    pub failures: Section<FailureView>,
    pub queue_removals: Section<QueueRemovalView>,
    /// Webhook patch drift over the last `DRIFT_DAYS` days, by field group and event.
    pub patch_drift: Section<Vec<DriftRow>>,
}

/// How many days of patch drift the Health tab adds up.
pub const DRIFT_DAYS: i64 = 7;

/// One field group's webhook patches from one event, over `DRIFT_DAYS`: how many patches
/// wrote it, and how many later full reads confirmed or corrected them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftRow {
    pub field: String,
    pub event: String,
    pub patched: i64,
    pub confirmed: i64,
    pub corrected: i64,
}

impl EngineHealth {
    /// Whether any stored engine row is shown (a section that failed to read counts, so its
    /// error stays on the page).
    pub fn has_stored(&self) -> bool {
        let queue = self.queue.as_ref().map_or(true, |q| !q.rows.is_empty());
        let repos = self.repos.as_ref().map_or(true, |r| !r.is_empty());
        let observes = self.failures.as_ref().map_or(true, |f| f.observes > 0);
        let removals = self.queue_removals.as_ref().map_or(true, |r| r.total > 0);
        let drift = self.patch_drift.as_ref().map_or(true, |d| !d.is_empty());
        queue || repos || observes || removals || drift
    }

    /// When the next reconcile is due: the run loop's plan, else the last reconcile plus
    /// the effective interval. `None` before the first reconcile or when not running here.
    pub fn next_reconcile(&self) -> Option<OffsetDateTime> {
        let rt = self.runtime.as_ref()?;
        rt.next_reconcile.or_else(|| {
            let every = time::Duration::try_from(self.reconcile.effective).ok()?;
            rt.last_reconcile.map(|m| m.at + every)
        })
    }
}

fn logged<T>(what: &'static str, r: crate::store::StoreResult<T>) -> Section<T> {
    r.map_err(|e| {
        eprintln!("engine health: {what}: {e}");
        what
    })
}

fn queue_view(rows: Vec<EngineWork>, now: OffsetDateTime) -> QueueView {
    let capped = rows.len() as u32 >= ENGINE_QUEUE_LIMIT;
    let mut counts = QueueCounts::default();
    let rows = rows
        .into_iter()
        .map(|w| {
            let state = QueueState::of(&w, now);
            match state {
                QueueState::Queued => counts.queued += 1,
                QueueState::Leased => counts.leased += 1,
                QueueState::Retrying => counts.retrying += 1,
                QueueState::LeaseExpired => counts.lease_expired += 1,
            }
            let pr = w.key.number != REPO_WORK;
            let target = if pr {
                format!("{} #{}", w.key.repo_path, w.key.number)
            } else {
                w.key.repo_path.clone()
            };
            let pr_url =
                (pr && w.key.forge == ForgeKind::Github.as_str() && w.key.host == "github.com")
                    .then(|| {
                        format!(
                            "https://github.com/{}/pull/{}",
                            w.key.repo_path, w.key.number
                        )
                    });
            QueueRow {
                target,
                pr_url,
                reason: w.reason,
                origin: w.origin,
                origin_detail: w.origin_detail,
                state,
                attempts: w.attempts,
                not_before: w.not_before,
                lease_until: w.lease_until,
                error_class: w.last_error_class,
                error: w.last_error,
            }
        })
        .collect();
    QueueView {
        rows,
        counts,
        capped,
    }
}

async fn repos_view(
    store: &dyn Store,
    host: &str,
    now: time::OffsetDateTime,
) -> crate::store::StoreResult<Vec<RepoRow>> {
    type Key = (String, String, String);
    let qualifying = qualifying_repos(store, host, now).await?;
    let latest = store.latest_engine_observations().await?;
    let counts = store.engine_snapshot_counts().await?;
    // Keyed by path first, so the rows come out ordered by path.
    let mut rows: BTreeMap<(String, String, String), RepoRow> = BTreeMap::new();
    let blank = |path: &str| RepoRow {
        repo: path.to_string(),
        last: None,
        snapshots_open: 0,
        snapshots_total: 0,
        note: RepoNote::None,
    };
    let order = |k: &Key| (k.2.clone(), k.1.clone(), k.0.clone());
    let mut qualifies: std::collections::HashSet<Key> = std::collections::HashSet::new();
    for r in &qualifying {
        let k = (r.forge.as_str().to_string(), r.host.clone(), r.path.clone());
        rows.entry(order(&k)).or_insert_with(|| blank(&r.path));
        qualifies.insert(k);
    }
    for o in latest {
        let k = (
            o.key.forge.clone(),
            o.key.host.clone(),
            o.key.repo_path.clone(),
        );
        let path = o.key.repo_path.clone();
        rows.entry(order(&k)).or_insert_with(|| blank(&path)).last = Some(o);
    }
    for c in counts {
        let k = (c.forge.clone(), c.host.clone(), c.repo_path.clone());
        let row = rows.entry(order(&k)).or_insert_with(|| blank(&c.repo_path));
        row.snapshots_open = c.open;
        row.snapshots_total = c.total;
    }
    Ok(rows
        .into_iter()
        .map(|((path, host, forge), mut row)| {
            let k = (forge, host, path);
            row.note = if !qualifies.contains(&k) {
                RepoNote::NoLongerRead
            } else {
                match &row.last {
                    None => RepoNote::Never,
                    Some(o) if o.outcome == ObserveOutcome::Failed => {
                        RepoNote::Failed(o.error_class.clone().unwrap_or_else(|| "unknown".into()))
                    }
                    Some(o) if o.truncated => RepoNote::Truncated,
                    Some(_) => RepoNote::None,
                }
            };
            row
        })
        .collect())
}

async fn failures_view(
    store: &dyn Store,
    since: OffsetDateTime,
) -> crate::store::StoreResult<FailureView> {
    let tally = store.engine_observation_tally(since).await?;
    let observes = tally.iter().map(|t| t.count).sum();
    let mut failures: Vec<(String, i64)> = Vec::new();
    let mut by_origin: Vec<(String, i64)> = Vec::new();
    for t in &tally {
        let origin = t.origin.map_or("not recorded", WorkOrigin::as_str);
        match by_origin.iter_mut().find(|(o, _)| o == origin) {
            Some((_, n)) => *n += t.count,
            None => by_origin.push((origin.to_string(), t.count)),
        }
    }
    by_origin.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for t in tally
        .into_iter()
        .filter(|t| t.outcome == ObserveOutcome::Failed)
    {
        let class = t.error_class.unwrap_or_else(|| "unknown".into());
        match failures.iter_mut().find(|(c, _)| *c == class) {
            Some((_, n)) => *n += t.count,
            None => failures.push((class, t.count)),
        }
    }
    failures.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(FailureView {
        observes,
        failures,
        by_origin,
    })
}

async fn queue_removals_view(
    store: &dyn Store,
    now: OffsetDateTime,
) -> crate::store::StoreResult<QueueRemovalView> {
    let rows = store
        .engine_dequeue_removal_counts_since(now - time::Duration::hours(24))
        .await?;
    let mut counts = BTreeMap::<String, i64>::new();
    for row in rows {
        let reason =
            crate::delivery::engine::decide::dequeue_note::reason_words(row.reason.as_deref());
        *counts.entry(reason).or_default() += row.count;
    }
    let mut reasons: Vec<_> = counts
        .into_iter()
        .map(|(reason, count)| QueueRemovalReasonCount { reason, count })
        .collect();
    reasons.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));
    let total = reasons.iter().map(|r| r.count).sum();
    Ok(QueueRemovalView { reasons, total })
}

async fn drift_view(
    store: &dyn Store,
    now: OffsetDateTime,
) -> crate::store::StoreResult<Vec<DriftRow>> {
    let since = crate::store::webhook_day(now - time::Duration::days(DRIFT_DAYS - 1));
    let mut out: Vec<DriftRow> = Vec::new();
    for r in store.patch_drift(since).await? {
        match out
            .iter_mut()
            .find(|o| o.field == r.field && o.event == r.event)
        {
            Some(o) => {
                o.patched += r.patched;
                o.confirmed += r.confirmed;
                o.corrected += r.corrected;
            }
            None => out.push(DriftRow {
                field: r.field,
                event: r.event,
                patched: r.patched,
                confirmed: r.confirmed,
                corrected: r.corrected,
            }),
        }
    }
    Ok(out)
}

/// The Health tab's figures at `now`. Never fails: each section carries its own read error.
pub async fn health(
    store: &dyn Store,
    config: &ServerConfig,
    has_github: bool,
    runtime: &EngineRuntime,
    window: HealthWindow,
    now: OffsetDateTime,
) -> EngineHealth {
    let view = runtime.view();
    let host = view
        .as_ref()
        .map(|v| v.host.clone())
        .unwrap_or_else(|| github_host(&config.github.api_url));
    let webhooks = forge_webhooks::summary(store, ForgeKind::Github.as_str(), now).await;
    let webhooks = logged("could not read the webhook health", webhooks).ok();
    let healthy = webhooks.as_ref().map(|s| s.healthy);
    let reconcile = ReconcileView {
        configured: config.engine_reconcile,
        effective: forge_webhooks::reconcile_interval(
            config.engine_reconcile,
            config.github.poll,
            healthy.unwrap_or(false),
        ),
        webhooks_healthy: healthy,
        last_webhook: webhooks.and_then(|s| s.last_ok_at),
    };
    // The engine in this process is evidence too (before its first pass is stored, or when
    // the stored pass could not be read).
    let local = view.as_ref().map(|v| EnginePass {
        at: v.last_reconcile.map_or(v.started_at, |m| m.at),
        host: crate::bridge::short_hostname(),
        role: config.role.name().to_string(),
    });
    // The stored pass first, whatever this process's own credential: a web process without
    // one can sit beside a worker that runs the engine.
    let fresh = time::Duration::try_from(reconcile.configured.saturating_mul(FRESH_PASSES))
        .unwrap_or(time::Duration::MAX);
    let (stored, failed) = match logged(
        "could not read the last engine pass",
        store.last_engine_pass().await,
    ) {
        Ok(p) => (p, false),
        Err(_) => (None, true),
    };
    // The newer of the stored pass and this process's own, judged alike.
    let mode = match [stored, local].into_iter().flatten().max_by_key(|p| p.at) {
        Some(pass) if now - pass.at <= fresh => EngineMode::Running(pass),
        Some(pass) => EngineMode::Stale(pass),
        None if failed => EngineMode::Unknown,
        None if !has_github => EngineMode::Off,
        None => EngineMode::NoPass,
    };
    let queue = logged(
        "could not read the work queue",
        store.list_engine_work(ENGINE_QUEUE_LIMIT).await,
    )
    .map(|rows| queue_view(rows, now));
    let repos = logged(
        "could not read the repos",
        repos_view(store, &host, now).await,
    );
    let failures = logged(
        "could not read the observe log",
        failures_view(store, now - window.duration()).await,
    );
    let queue_removals = logged(
        "could not read merge-queue removal actions",
        queue_removals_view(store, now).await,
    );
    let patch_drift = logged(
        "could not read the webhook patch drift",
        drift_view(store, now).await,
    );
    EngineHealth {
        now,
        mode,
        role: config.role.name(),
        reconcile,
        retention_days: config.engine_log_retention_days,
        runtime: view,
        queue,
        repos,
        window,
        failures,
        queue_removals,
        patch_drift,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_parses_its_three_words_only() {
        for w in HealthWindow::ALL {
            assert_eq!(HealthWindow::parse(w.as_str()), Some(w));
        }
        assert_eq!(HealthWindow::parse("5m"), None);
        assert_eq!(HealthWindow::parse(""), None);
        assert_eq!(HealthWindow::default(), HealthWindow::Day);
    }
}
