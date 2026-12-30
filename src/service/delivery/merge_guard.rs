//! The auto-merge follow-up guard: when a project's follow-up rate (merges reverted or fixed
//! forward within seven days, per 1,000 merges, `delivery::followups`) over the last
//! `GUARD_DAYS` days goes above `delivery.auto_merge_guard_rate` with at least
//! `delivery.auto_merge_guard_min_merges` merges, it leaves the owner a note in Needs you
//! and, under `delivery.auto_merge_guard` = `pause`, turns on `delivery.auto_merge_paused`.
//!
//! It acts once per rise. What it acted on is kept per project (`STATE_KEY`): the merges
//! in the window that had been followed up then. It acts again only when the window holds
//! a followed-up merge not among them (a new follow-up), or when a project it only warned
//! switches to `pause`, so an owner who resumes auto-merge is not paused again on the same
//! data. A window that drops to or under the threshold, or below the sample, clears it,
//! and the next rise acts afresh. It never resumes auto-merge itself: that is the owner's
//! call.

use serde::{Deserialize, Serialize};
use serde_json::json;
use time::{Duration, OffsetDateTime};

use super::{DeliveryError, DeliveryService};
use crate::delivery::followups::{FollowupCounts, MergeOutcome};
use crate::domain::{
    Actor, Address, Importance, Message, MessageId, MessageKind, Project, ProjectId,
};
use crate::events::Event;
use crate::settings::{Effective, SettingScope, StoredSetting};
use crate::store::{Store, StoreError};

/// The rolling window the guard judges, in days.
pub const GUARD_DAYS: i64 = 30;

/// Where the guard keeps what it last acted on, per project.
// shortcut: an unregistered settings row (no migration, hidden from every settings view);
// move it to its own table if the guard grows more state.
pub const STATE_KEY: &str = "delivery.auto_merge_guard_state";

/// Who the guard's writes are recorded as.
pub const GUARD_ACTOR: &str = "auto-merge guard";

/// What the guard last acted on in one project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardState {
    /// The followed-up merges (`repo#number`) in the window when it acted, less those that
    /// have left it since.
    pub followed: Vec<String>,
    pub merges: i64,
    /// When it acted.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// Whether it turned on `delivery.auto_merge_paused` then.
    pub paused: bool,
}

/// One project's guard, as the Engine page shows it.
#[derive(Debug, Clone)]
pub struct GuardView {
    pub project: ProjectId,
    pub project_name: String,
    /// `warn` or `pause`.
    pub mode: &'static str,
    pub threshold: i64,
    pub min_merges: i64,
    pub counts: FollowupCounts,
    /// The followed-up merges in the window (`repo#number`).
    pub followed: Vec<String>,
    pub state: Option<GuardState>,
}

impl GuardView {
    /// The window's rate, per 1,000 merges.
    pub fn rate(&self) -> Option<f64> {
        self.counts.rate()
    }

    /// Enough merges to judge.
    pub fn sampled(&self) -> bool {
        self.counts.merges >= self.min_merges
    }

    /// Above the threshold on enough merges.
    pub fn over(&self) -> bool {
        self.sampled() && self.rate().is_some_and(|r| r > self.threshold as f64)
    }

    /// Whether it should act now: over, and no state, a new follow-up since it acted, or a
    /// warning only while the guard now pauses.
    fn trips(&self) -> bool {
        self.over()
            && self.state.as_ref().is_none_or(|s| {
                (self.mode == "pause" && !s.paused)
                    || self.followed.iter().any(|k| !s.followed.contains(k))
            })
    }

    /// The rate in words: `250.0 per 1,000 (5 of 20 merges)`.
    pub fn rate_words(&self) -> String {
        match self.rate() {
            Some(r) => format!(
                "{r:.1} per 1,000 ({} of {} merges)",
                self.counts.followed_up, self.counts.merges
            ),
            None => "no merges".into(),
        }
    }

    /// The guard's state in words; `paused` is whether `delivery.auto_merge_paused` is on now.
    pub fn state_words(&self, paused: bool) -> String {
        if !self.sampled() {
            return format!(
                "Not judged: {} of the {} merges it needs",
                self.counts.merges, self.min_merges
            );
        }
        match (&self.state, self.over()) {
            (_, false) => "Under the threshold".into(),
            (Some(s), true) if s.paused && paused => "Paused auto-merge".into(),
            (Some(s), true) if s.paused => {
                "Over the threshold; you resumed, it pauses again on a new follow-up".into()
            }
            (Some(_), true) => "Over the threshold; warned you".into(),
            (None, true) => "Over the threshold; acts on the next engine pass".into(),
        }
    }
}

/// Whether the guard watches a project under `settings`: it and auto-merge are on there.
fn watched(settings: &Effective) -> bool {
    settings.auto_merge_guard() != "off" && settings.auto_merge() != "off"
}

/// The guard's view of `project` under `settings`, from its merges of the last
/// `GUARD_DAYS` (`outcomes`) and its stored state from `rows` (the project's own settings
/// rows); `None` when the guard or auto-merge is off there.
pub fn view(
    project: &Project,
    settings: &Effective,
    rows: &[StoredSetting],
    outcomes: &[MergeOutcome],
    now: OffsetDateTime,
) -> Option<GuardView> {
    if !watched(settings) {
        return None;
    }
    let mode = settings.auto_merge_guard();
    let since = now - Duration::days(GUARD_DAYS);
    Some(GuardView {
        project: project.id,
        project_name: project.display_name.clone(),
        mode,
        threshold: settings.auto_merge_guard_rate(),
        min_merges: settings.auto_merge_guard_min_merges(),
        counts: crate::delivery::followups::count(outcomes, since, now),
        followed: outcomes
            .iter()
            .filter(|o| o.reverted || o.fixed_forward)
            .map(|o| format!("{}#{}", o.repo, o.number))
            .collect(),
        state: rows
            .iter()
            .find(|r| r.key == STATE_KEY)
            .and_then(|r| serde_json::from_value(r.value.clone()).ok()),
    })
}

/// Every project's guard (those with it and auto-merge on), and whether
/// `delivery.auto_merge_paused` is on: one settings read, and one merge read for every
/// watched project.
pub async fn views(
    store: &dyn Store,
    now: OffsetDateTime,
) -> Result<(Vec<GuardView>, bool), StoreError> {
    let (views, paused, _) = views_and_stale(store, now).await?;
    Ok((views, paused))
}

/// `views`, and the projects not watched now that still hold a guard state: one switched
/// off keeps none, so switching it back on judges afresh.
async fn views_and_stale(
    store: &dyn Store,
    now: OffsetDateTime,
) -> Result<(Vec<GuardView>, bool, Vec<ProjectId>), StoreError> {
    let mut user = Vec::new();
    let mut own: std::collections::HashMap<ProjectId, Vec<StoredSetting>> = Default::default();
    for (scope, row) in store.all_settings().await? {
        match scope {
            SettingScope::User => user.push(row),
            SettingScope::Project(p) => own.entry(p).or_default().push(row),
        }
    }
    let live = store.live_config_snapshots().await?;
    let workspace = crate::service::config_files::file_layers(&live, None);
    let paused = Effective::resolve_layers(&user, None, &workspace).auto_merge_paused();
    let mut resolved = Vec::new();
    for p in store.list_projects().await? {
        let rows = own.remove(&p.id).unwrap_or_default();
        let files = crate::service::config_files::file_layers(&live, Some(p.id));
        let settings = Effective::resolve_layers(&user, Some(&rows), &files);
        resolved.push((p, settings, rows));
    }
    let mut merges: std::collections::HashMap<ProjectId, Vec<MergeOutcome>> = Default::default();
    if resolved.iter().any(|(_, s, _)| watched(s)) {
        let since = now - Duration::days(GUARD_DAYS);
        for (p, o) in store.delivery_merge_outcomes_by_project(since, now).await? {
            merges.entry(p).or_default().push(o);
        }
    }
    let mut out = Vec::new();
    let mut stale = Vec::new();
    for (p, settings, rows) in resolved {
        let outcomes = merges.get(&p.id).map_or(&[][..], Vec::as_slice);
        match view(&p, &settings, &rows, outcomes, now) {
            Some(v) => out.push(v),
            None if rows.iter().any(|r| r.key == STATE_KEY) => stale.push(p.id),
            None => {}
        }
    }
    Ok((out, paused, stale))
}

impl DeliveryService {
    /// Runs the guard over every watched project: acts on each that trips, clears the state
    /// of each no longer over, and drops follow-ups that left the window from the rest.
    /// The projects it acted on.
    pub async fn auto_merge_guard(&self) -> Result<Vec<ProjectId>, DeliveryError> {
        let now = self.clock.now();
        let (views, mut paused, stale) = views_and_stale(&*self.store, now).await?;
        for p in stale {
            self.put_state(SettingScope::Project(p), None, now).await?;
        }
        let mut acted = Vec::new();
        for v in views {
            let scope = SettingScope::Project(v.project);
            if v.trips() {
                let pause = v.mode == "pause";
                let paused_now = pause && !paused;
                if paused_now {
                    self.store
                        .put_setting(
                            SettingScope::User,
                            "delivery.auto_merge_paused",
                            Some(&json!(true)),
                            GUARD_ACTOR,
                            now,
                        )
                        .await?;
                    self.settings_changed(SettingScope::User, "delivery.auto_merge_paused")
                        .await;
                    paused = true;
                }
                // The note first: a failed state write repeats it, never loses it.
                self.guard_note(&v, pause, paused_now).await?;
                let state = GuardState {
                    followed: v.followed.clone(),
                    merges: v.counts.merges,
                    at: now,
                    paused: pause,
                };
                self.put_state(scope, Some(&state), now).await?;
                acted.push(v.project);
            } else if let Some(s) = &v.state {
                if !v.over() {
                    self.put_state(scope, None, now).await?;
                } else if s.followed.iter().any(|k| !v.followed.contains(k)) {
                    // Keep only those still in the window, so the state stays small.
                    let kept = GuardState {
                        followed: v.followed.clone(),
                        ..s.clone()
                    };
                    self.put_state(scope, Some(&kept), now).await?;
                }
            }
        }
        Ok(acted)
    }

    async fn put_state(
        &self,
        scope: SettingScope,
        state: Option<&GuardState>,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let value = state.map(|s| serde_json::to_value(s).unwrap_or_default());
        self.store
            .put_setting(scope, STATE_KEY, value.as_ref(), GUARD_ACTOR, now)
            .await?;
        Ok(())
    }

    async fn settings_changed(&self, scope: SettingScope, key: &str) {
        if let Some(bus) = &self.events {
            bus.emit(Event::settings_changed(scope, key)).await;
        }
    }

    /// The owner's note: high importance, so it shows in Needs you.
    async fn guard_note(
        &self,
        v: &GuardView,
        pause: bool,
        paused_now: bool,
    ) -> Result<(), StoreError> {
        let rate = v.rate().unwrap_or_default();
        let what = if paused_now {
            "Axle paused auto-merge in every project (delivery.auto_merge_paused). Read the \
             follow-ups on the Metrics page; when you are ready, turn Pause auto-merge off in \
             Settings. The guard does not pause again until another follow-up lands in its \
             window."
        } else if pause {
            "Auto-merge was already paused (delivery.auto_merge_paused); it stays paused \
             until you turn Pause auto-merge off in Settings."
        } else {
            "Auto-merge keeps merging: this project's guard only warns \
             (delivery.auto_merge_guard is warn). Set it to pause to stop auto-merge when \
             this happens, or turn Pause auto-merge on in Settings yourself."
        };
        let note = Message {
            id: MessageId::new(),
            project_id: Some(v.project),
            from: Actor::Human,
            to: Address::Human,
            subject: Some(format!(
                "{}: follow-up rate {rate:.0} per 1,000 merges in {}",
                if paused_now {
                    "Auto-merge paused"
                } else {
                    "Auto-merge guard"
                },
                v.project_name
            )),
            body: format!(
                "{} of the {} merges in {} over the last {GUARD_DAYS} days were reverted or \
                 fixed forward within seven days: {rate:.1} per 1,000 merges, above the \
                 guard's threshold of {} (delivery.auto_merge_guard_rate).\n\n{what}",
                v.counts.followed_up, v.counts.merges, v.project_name, v.threshold,
            ),
            importance: Importance::High,
            task_id: None,
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let note = self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        Ok(())
    }
}
