//! Settings: resolving the effective values (for the UI, `settings_get`, `whoami` and
//! `GET /v1/settings`) and the human's writes. Agents only ever read; the UI is the one
//! writer.
//!
//! Reads go through `AppState`'s store, which reuses them for up to `store::cache::
//! SETTINGS_TTL` (30 s) and drops them after each write in this process, so a change made
//! here is seen at once and one made elsewhere (another replica, the database directly)
//! within 30 s. Callers that write publish `Event::SettingsChanged`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast::error::RecvError;

use crate::domain::ProjectId;
use crate::events::{Event, EventBus};
use crate::http::Shutdown;
use crate::service::config_files::file_layers;
use crate::settings::{
    Effective, FileLayers, SettingError, SettingScope, StoredSetting, check, check_key,
};
use crate::store::cache::StoreCache;
use crate::store::{AttentionThresholds, DoneFilter, Store, StoreError, TaskFilter};

/// Who the UI's writes are recorded as.
pub const HUMAN: &str = "human";

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error(transparent)]
    Invalid(#[from] SettingError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The settings that apply to `project` (its overrides over the owner's defaults, with the
/// workspace repo's and its repo's config files), or the owner's defaults over the
/// workspace repo's for `None`. A folded project resolves to its survivor.
pub async fn effective(
    store: &dyn Store,
    project: Option<ProjectId>,
) -> Result<Effective, StoreError> {
    Ok(resolve(store, project).await?.1)
}

/// The delivery engine, tier previews and Registry need the project's full catalog.
/// Other settings consumers, including wake routing, need no registry reads.
pub async fn effective_with_presets(
    store: &dyn Store,
    project: Option<ProjectId>,
) -> Result<Effective, StoreError> {
    let (survivor, effective) = resolve(store, project).await?;
    with_presets(store, survivor, effective).await
}

async fn resolve(
    store: &dyn Store,
    project: Option<ProjectId>,
) -> Result<(Option<ProjectId>, Effective), StoreError> {
    let user = store.list_settings(SettingScope::User).await?;
    let rows = match project {
        Some(p) => Some(store.list_settings(SettingScope::Project(p)).await?),
        None => None,
    };
    // A folded project's file is its survivor's, as its rows are.
    let survivor = match project {
        Some(p) => Some(store.get_project(p).await?.map_or(p, |x| x.id)),
        None => None,
    };
    let files = file_layers(&store.live_config_snapshots().await?, survivor);
    Ok((
        survivor,
        Effective::resolve_layers(&user, rows.as_deref(), &files),
    ))
}

/// Add the same live project presets to the Settings picker and the engine.
pub(crate) async fn with_presets(
    store: &dyn Store,
    project: Option<ProjectId>,
    mut effective: Effective,
) -> Result<Effective, StoreError> {
    if let Some(project) = project {
        crate::service::registry::packs::add_presets(store, project, &mut effective).await?;
    }
    Ok(effective)
}

/// Refuses a write to a key the workspace repo locks.
async fn check_unlocked(store: &dyn Store, key: &'static str) -> Result<(), SettingsError> {
    if file_layers(&store.live_config_snapshots().await?, None).locks(key) {
        return Err(SettingError::Locked(key).into());
    }
    Ok(())
}

/// The model `agent` should write a plan on in `project`: `work.planning_model`'s, or for
/// "best" the best its host and harness reported (`Effective::planning_model`). `None`: the
/// agent's most capable model.
pub async fn planning_model(
    store: &dyn Store,
    project: ProjectId,
    agent: &crate::domain::Agent,
) -> Result<Option<String>, StoreError> {
    let e = effective(store, Some(project)).await?;
    if let Some(m) = e.planning_model_set(&agent.harness) {
        return Ok(Some(m));
    }
    let reported = store
        .reported_models()
        .await?
        .into_iter()
        .find(|h| h.host == agent.host && h.harness == agent.harness)
        .map(|h| h.models)
        .unwrap_or_default();
    Ok(e.planning_model(&agent.harness, &reported))
}

/// The owner's settings with every failure read as "use the defaults": pages that only
/// style themselves by a setting must never fail because of it.
pub async fn effective_or_defaults(store: &dyn Store, project: Option<ProjectId>) -> Effective {
    match effective(store, project).await {
        Ok(e) => e,
        Err(e) => {
            eprintln!("axl: settings unavailable, using defaults: {e}");
            Effective::defaults()
        }
    }
}

/// Clears `cache`'s settings on every `SettingsChanged` on `bus` until `shutdown` fires; a
/// lagged subscriber clears them too (it may have missed one). A write in this process has
/// already cleared them in the store; this covers the events that report writes it did not
/// make (a relay from another replica), and the TTL covers the rest.
pub fn spawn_cache_subscriber(
    cache: Arc<StoreCache>,
    bus: &EventBus,
    shutdown: Shutdown,
) -> tokio::task::JoinHandle<()> {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                next = rx.recv() => next,
                () = shutdown.wait() => break,
            };
            match next {
                Ok(Event::SettingsChanged { .. } | Event::Lagged { .. })
                | Err(RecvError::Lagged(_)) => {
                    cache.clear_settings();
                }
                Ok(_) => {}
                Err(RecvError::Closed) => break,
            }
        }
    })
}

/// Validates and stores `value` for `key` in `scope`. Returns whether it changed.
pub async fn set(
    store: &dyn Store,
    now: OffsetDateTime,
    scope: SettingScope,
    key: &str,
    value: &Value,
) -> Result<bool, SettingsError> {
    let (spec, value) = check(scope, key, value)?;
    check_unlocked(store, spec.key).await?;
    check_jobs(store, scope, spec.key, &value).await?;
    Ok(store
        .put_setting(scope, spec.key, Some(&value), HUMAN, now)
        .await?)
}

/// `set`, only while the scope's own value of `key` is still `expected` (`None`: unset).
/// `Ok(None)`: it changed meanwhile, nothing was written; read it again and retry.
pub async fn set_if(
    store: &dyn Store,
    now: OffsetDateTime,
    scope: SettingScope,
    key: &str,
    expected: Option<&Value>,
    value: &Value,
) -> Result<Option<bool>, SettingsError> {
    let (spec, value) = check(scope, key, value)?;
    check_unlocked(store, spec.key).await?;
    check_jobs(store, scope, spec.key, &value).await?;
    Ok(store
        .put_setting_if(scope, spec.key, expected, Some(&value), HUMAN, now)
        .await?)
}

/// `work.schedules` may name only standing jobs of its project, so only in a project's
/// settings. (A job deleted later leaves the name; the ticker then creates the task with no
/// job.) `set` checks it too; a form that saves several keys calls it before writing any.
pub async fn check_jobs(
    store: &dyn Store,
    scope: SettingScope,
    key: &'static str,
    value: &Value,
) -> Result<(), SettingsError> {
    if key != "work.schedules" {
        return Ok(());
    }
    let named: Vec<(&String, &str)> = value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, s)| Some((name, s.get("job")?.as_str()?)))
        .collect();
    let Some((name, job)) = named.first() else {
        return Ok(());
    };
    let why = match scope {
        SettingScope::User => Some(format!(
            "schedule {name} names job {job:?}, but a standing job belongs to one project: \
             set the schedule in that project's settings"
        )),
        SettingScope::Project(p) => {
            let jobs = store.list_standing_jobs(p).await?;
            named
                .iter()
                .find(|(_, job)| !jobs.iter().any(|j| j.name == *job))
                .map(|(name, job)| {
                    format!("schedule {name} names job {job:?}, which this project does not have")
                })
        }
    };
    match why {
        Some(why) => Err(SettingError::Invalid { key, why }.into()),
        None => Ok(()),
    }
}

/// Clears `key` in `scope`, so it inherits again. Returns whether it changed.
pub async fn reset(
    store: &dyn Store,
    now: OffsetDateTime,
    scope: SettingScope,
    key: &str,
) -> Result<bool, SettingsError> {
    let spec = check_key(scope, key)?;
    // A row under the key's old name would otherwise come back as its value.
    let old = match crate::settings::old_name(spec.key) {
        Some(old) => store.put_setting(scope, old, None, HUMAN, now).await?,
        None => false,
    };
    Ok(store.put_setting(scope, spec.key, None, HUMAN, now).await? || old)
}

/// A one-key write ([`write`]): its spec, the scope's own value before it (`None`: it set
/// none), and whether anything changed.
#[derive(Debug, Clone)]
pub struct Written {
    pub spec: &'static crate::settings::KeySpec,
    pub previous: Option<Value>,
    pub changed: bool,
}

/// The human's write of one key (the UI's settings rows and `/v1/operator/settings`):
/// `Some(value)` sets it (`set`), `None` resets it (`reset`). A change is published on
/// `bus` (`SettingsChanged`).
pub async fn write(
    store: &dyn Store,
    bus: &EventBus,
    now: OffsetDateTime,
    scope: SettingScope,
    key: &str,
    value: Option<&Value>,
) -> Result<Written, SettingsError> {
    let spec = check_key(scope, key)?;
    let previous = store
        .list_settings(scope)
        .await?
        .into_iter()
        .find(|r| r.key == spec.key)
        .map(|r| r.value);
    let changed = match value {
        Some(v) => set(store, now, scope, spec.key, v).await?,
        None => reset(store, now, scope, spec.key).await?,
    };
    if changed {
        bus.emit(Event::settings_changed(scope, spec.key)).await;
    }
    Ok(Written {
        spec,
        previous,
        changed,
    })
}

/// Every project's effective settings at once, from one read: projects that set nothing
/// share the owner's.
#[derive(Debug, Clone)]
pub struct AllEffective {
    user: Effective,
    projects: HashMap<ProjectId, Effective>,
}

impl AllEffective {
    /// Every key at its built-in default, for every project.
    pub fn defaults() -> Self {
        Self {
            user: Effective::defaults(),
            projects: HashMap::new(),
        }
    }

    /// Resolves the owner's rows and each project's.
    pub fn from_rows(
        user: &[StoredSetting],
        projects: HashMap<ProjectId, Vec<StoredSetting>>,
    ) -> Self {
        Self::from_layers(user, projects, &[])
    }

    /// [`from_rows`](Self::from_rows) with the config file layers in force: a project with
    /// a repo file but no rows of its own gets its own entry too.
    pub fn from_layers(
        user: &[StoredSetting],
        mut projects: HashMap<ProjectId, Vec<StoredSetting>>,
        live: &[crate::store::ConfigSnapshot],
    ) -> Self {
        for p in live.iter().filter_map(|s| s.project_id) {
            projects.entry(ProjectId::from(p)).or_default();
        }
        let workspace = file_layers(live, None);
        Self {
            user: Effective::resolve_layers(user, None, &workspace),
            projects: projects
                .into_iter()
                .map(|(p, rows)| {
                    let files = FileLayers {
                        repo: file_layers(live, Some(p)).repo,
                        ..workspace.clone()
                    };
                    (p, Effective::resolve_layers(user, Some(&rows), &files))
                })
                .collect(),
        }
    }

    /// The settings that apply to `project` (the owner's for `None` or a project with no
    /// rows of its own).
    pub fn get(&self, project: Option<ProjectId>) -> &Effective {
        project
            .and_then(|p| self.projects.get(&p))
            .unwrap_or(&self.user)
    }

    /// The owner's settings, then each project's that sets something of its own.
    pub fn iter(&self) -> impl Iterator<Item = &Effective> {
        std::iter::once(&self.user).chain(self.projects.values())
    }

    /// Each project's `needs_you.min_importance` (the owner's for mail with no project).
    pub fn attention_thresholds(&self) -> AttentionThresholds {
        let mut projects: Vec<_> = self
            .projects
            .iter()
            .map(|(p, e)| (*p, e.needs_you_min_importance()))
            .collect();
        projects.sort_by_key(|(p, _)| *p);
        AttentionThresholds {
            default: self.user.needs_you_min_importance(),
            projects,
        }
    }

    /// When `project`'s done tasks stop being unseen: done before this, they are auto-acked
    /// (`now - done.auto_ack_days`; the epoch when it is 0, so nothing is).
    pub fn done_cutoff(&self, project: Option<ProjectId>, now: OffsetDateTime) -> OffsetDateTime {
        done_cutoff(self.get(project), now)
    }

    /// Fills `filter`'s done cutoffs: the owner's as `done`'s `since` (unseen, or with
    /// `auto_acked` the auto-acked ones), and each project that sets its own in
    /// `done_since_by_project`. A task always goes by its own project's setting. The
    /// auto-acked set is top-level tasks only, like the board's Done column and its Ack: a
    /// subtask is seen with its parent.
    pub fn done_filter(&self, filter: &mut TaskFilter, auto_acked: bool, now: OffsetDateTime) {
        let since = done_cutoff(&self.user, now);
        filter.done = if auto_acked {
            filter.top_level = true;
            DoneFilter::AutoAckedUnseen { since }
        } else {
            DoneFilter::Unseen { since }
        };
        let mut by_project: Vec<_> = self
            .projects
            .iter()
            .map(|(p, e)| (*p, done_cutoff(e, now)))
            .collect();
        by_project.sort_by_key(|(p, _)| *p);
        filter.done_since_by_project = by_project;
    }
}

/// `now - done.auto_ack_days` for `e`, or the epoch when auto-ack is off.
pub fn done_cutoff(e: &Effective, now: OffsetDateTime) -> OffsetDateTime {
    match e.auto_ack_days() {
        Some(days) => now - Duration::days(i64::from(days)),
        None => OffsetDateTime::UNIX_EPOCH,
    }
}

/// [`AllEffective`] from one store read.
pub async fn all_effective(store: &dyn Store) -> Result<AllEffective, StoreError> {
    let mut user = Vec::new();
    let mut by_project: HashMap<ProjectId, Vec<StoredSetting>> = HashMap::new();
    for (scope, row) in store.all_settings().await? {
        match scope {
            SettingScope::User => user.push(row),
            SettingScope::Project(p) => by_project.entry(p).or_default().push(row),
        }
    }
    let live = store.live_config_snapshots().await?;
    Ok(AllEffective::from_layers(&user, by_project, &live))
}
