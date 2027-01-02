//! Release and deploy settings: the five `project_delivery` fields (`delivery.stages`,
//! `delivery.release_source`, `delivery.tag_pattern`, `delivery.deploy_source`,
//! `delivery.required_environment`) as registered settings, with All projects defaults,
//! config files and per-project overrides.
//!
//! The store's guarded SQL still reads `project_delivery` (stage moves, late links, the
//! fallback candidates) inside its transactions, so for this release the table is kept as
//! the copy of each project's effective values, and every reader (the engine, the release
//! and deploy matchers, the board, `DeliveryService::settings`) reads that copy, so none can
//! disagree with the guarded SQL. It is kept in step in both directions:
//! - settings to table: [`DeliveryService::sync_release_settings`] rewrites a project's row
//!   when its effective settings differ, after every settings change and on a timer (a new
//!   project, a config file, another replica's write). The write is
//!   `Store::sync_project_delivery`, which resolves the settings again inside its own
//!   transaction, so a value computed from settings a later save replaced is never written;
//! - table to settings: `set_stages` and `set_sources` (the Project page form, the CLI and
//!   `/v1`) write the fields they change as the project's own settings, all at once or none
//!   (`Store::apply_settings_pack`), then the row the same way.
//!
//! A rolled-back binary reads only the table, which stays correct. The contract step, at
//! least one release later: move those SQL readers to the settings, then drop the five
//! columns and their archive export (`store/archive.rs`).

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::domain::{Project, ProjectDelivery, ProjectId};
use crate::events::{Event, EventBus};
use crate::service::settings;
use crate::settings::{SettingError, SettingScope, check};
use crate::store::{PackSetting, StagesApplied, StoreError};

use super::{DeliveryError, DeliveryService};

/// The five keys, in the Settings page's order.
pub const KEYS: [&str; 5] = [
    "delivery.stages",
    "delivery.release_source",
    "delivery.tag_pattern",
    "delivery.deploy_source",
    "delivery.required_environment",
];

/// Each key's value in `d`, as the registry stores it.
fn values(d: &ProjectDelivery) -> [(&'static str, Value); 5] {
    [
        (
            KEYS[0],
            json!(d.stages.iter().map(|s| s.as_str()).collect::<Vec<_>>()),
        ),
        (KEYS[1], json!(d.release_source.as_str())),
        (KEYS[2], json!(d.tag_pattern.as_deref().unwrap_or_default())),
        (KEYS[3], json!(d.deploy_source.as_str())),
        (KEYS[4], json!(d.required_environment)),
    ]
}

impl DeliveryService {
    /// Sets `changes` (key and value, the keys of [`KEYS`]) for `project` (a live one; the
    /// Project page's Delivery form saves through it) and rewrites its row. Only the changed fields are written, as the project's own settings, and only those
    /// whose value differs from the one in force, so every other field keeps inheriting.
    /// Refused before anything is written when a value is invalid or the workspace config
    /// repo locks one of them; all of them are written in one transaction. Then the row is
    /// rewritten from the settings (`force`: the delivering tasks are recomputed even when it
    /// holds them already, as a save always did).
    pub async fn set_release_fields(
        &self,
        project: &Project,
        changes: &[(&'static str, Value)],
    ) -> Result<StagesApplied, DeliveryError> {
        let scope = SettingScope::Project(project.id);
        let effective = settings::effective(&*self.store, Some(project.id)).await?;
        let row = match self.store.get_project_delivery(project.id).await? {
            Some(d) => d,
            None => ProjectDelivery::defaults(project, self.clock.now()),
        };
        let current = values(&effective.delivery(&project.key, row));
        let mut writes = Vec::new();
        for (key, value) in changes {
            let (spec, value) = check(scope, key, value).map_err(bad_field)?;
            if current.iter().any(|(k, v)| k == key && *v == value) {
                continue;
            }
            let entry = effective
                .get(spec.key)
                .ok_or_else(|| StoreError::Corrupt(format!("{key} is not registered")))?;
            if entry.locked {
                return Err(bad_field(SettingError::Locked(spec.key)));
            }
            writes.push((spec.key, value, entry));
        }
        if !writes.is_empty() {
            let pack: Vec<PackSetting<'_>> = writes
                .iter()
                .map(|(key, value, entry)| PackSetting {
                    key,
                    expected: entry.project.as_ref(),
                    from: &entry.value,
                    source: entry.source,
                    commit: entry.commit.as_deref(),
                    value,
                })
                .collect();
            let written = self
                .store
                .apply_settings_pack(project.id, &pack, settings::HUMAN, self.clock.now())
                .await?;
            if !written {
                return Err(DeliveryError::NotNow(
                    "The delivery settings changed meanwhile; reload and save again.".into(),
                ));
            }
            if let Some(bus) = &self.events {
                for (key, _, _) in &writes {
                    bus.emit(Event::settings_changed(scope, key)).await;
                }
            }
        }
        let applied = self
            .store
            .sync_project_delivery(
                project.id,
                self.clock.now(),
                true,
                Some(self.unblock_rule()),
            )
            .await?
            .unwrap_or_default();
        self.notify_stages_applied(&applied).await;
        Ok(applied)
    }

    /// Rewrites each project's `project_delivery` row whose five fields differ from its
    /// effective settings (`Store::sync_project_delivery`, which checks again against the
    /// settings in force when it writes), through the same guarded write as a settings save,
    /// so a change of stages finishes or moves tasks as saving them does. A project at the
    /// defaults with no row gets none. How many rows it rewrote; a failed write is logged and
    /// skipped.
    pub async fn sync_release_settings(&self) -> Result<usize, StoreError> {
        // A cheap first look through the cached settings; the store decides.
        let all = settings::all_effective(&*self.store).await?;
        let rows: HashMap<ProjectId, ProjectDelivery> = self
            .store
            .list_project_delivery()
            .await?
            .into_iter()
            .map(|d| (d.project_id, d))
            .collect();
        let now = self.clock.now();
        let mut changed = 0;
        for project in self.store.list_projects().await? {
            let base = rows
                .get(&project.id)
                .cloned()
                .unwrap_or_else(|| ProjectDelivery::defaults(&project, now));
            let want = all
                .get(Some(project.id))
                .delivery(&project.key, base.clone());
            if want.same_release_fields(&base) {
                continue;
            }
            match self
                .store
                .sync_project_delivery(project.id, now, false, Some(self.unblock_rule()))
                .await
            {
                Ok(Some(applied)) => {
                    self.notify_stages_applied(&applied).await;
                    changed += 1;
                }
                Ok(None) => {}
                Err(e) => eprintln!(
                    "axl: syncing the delivery settings of project {} failed: {e}",
                    project.id
                ),
            }
        }
        Ok(changed)
    }

    /// Runs `sync_release_settings` at once, after each settings change on `bus`, and every
    /// `service::wake::TICK` (a new project, or a change another replica made), until
    /// `term` fires.
    pub async fn run_release_settings_sync(
        self: Arc<Self>,
        bus: EventBus,
        term: crate::http::Shutdown,
    ) {
        let mut rx = bus.subscribe();
        loop {
            if let Err(e) = self.sync_release_settings().await {
                eprintln!("axl: syncing delivery settings failed: {e}");
            }
            let sleep = tokio::time::sleep(crate::service::wake::TICK);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    () = term.wait() => return,
                    next = rx.recv() => match next {
                        Ok(Event::SettingsChanged { .. } | Event::Lagged { .. })
                        | Err(RecvError::Lagged(_)) => break,
                        Ok(_) => {}
                        Err(RecvError::Closed) => return,
                    },
                }
            }
        }
    }
}

fn bad_field(e: SettingError) -> DeliveryError {
    DeliveryError::BadField(e.to_string())
}
