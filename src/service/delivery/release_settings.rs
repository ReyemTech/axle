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
//!   `/v1`) write the project's own settings first, then the row.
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
use crate::settings::{SettingError, SettingScope};
use crate::store::StoreError;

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
    /// Writes the keys where `next` differs from the project's effective settings as its
    /// own settings, so a save on the Project page becomes this project's override and an
    /// unchanged field keeps inheriting (compared with the settings, not the row, so a row
    /// the sync has not caught up with yet never turns an inherited value into an override).
    /// Refused, before anything is written, when the workspace config repo locks one of them.
    pub(super) async fn write_release_settings(
        &self,
        project: &Project,
        next: &ProjectDelivery,
    ) -> Result<(), DeliveryError> {
        let scope = SettingScope::Project(project.id);
        let current = settings::effective(&*self.store, Some(project.id))
            .await?
            .delivery(&project.key, next.clone());
        let changes: Vec<_> = values(next)
            .into_iter()
            .zip(values(&current))
            .filter(|((_, a), (_, b))| a != b)
            .map(|(change, _)| change)
            .collect();
        for (key, value) in &changes {
            crate::settings::check(scope, key, value).map_err(bad_field)?;
        }
        let now = self.clock.now();
        for (key, value) in &changes {
            match settings::set(&*self.store, now, scope, key, value).await {
                Ok(_) => {}
                Err(settings::SettingsError::Invalid(e)) => return Err(bad_field(e)),
                Err(settings::SettingsError::Store(e)) => return Err(e.into()),
            }
            if let Some(bus) = &self.events {
                bus.emit(Event::settings_changed(scope, key)).await;
            }
        }
        Ok(())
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
