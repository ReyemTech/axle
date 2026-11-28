//! Settings: resolving the effective values (for the UI, `settings_get`, `whoami` and
//! `GET /v1/settings`) and the human's writes. Agents only ever read; the UI is the one
//! writer.

use serde_json::Value;
use time::OffsetDateTime;

use crate::domain::ProjectId;
use crate::settings::{Effective, SettingError, SettingScope, check, check_key};
use crate::store::{Store, StoreError};

/// Who the UI's writes are recorded as.
pub const HUMAN: &str = "human";

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error(transparent)]
    Invalid(#[from] SettingError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The settings that apply to `project` (its overrides over the owner's defaults), or the
/// owner's defaults alone for `None`. A folded project resolves to its survivor.
pub async fn effective(
    store: &dyn Store,
    project: Option<ProjectId>,
) -> Result<Effective, StoreError> {
    let user = store.list_settings(SettingScope::User).await?;
    let project = match project {
        Some(p) => Some(store.list_settings(SettingScope::Project(p)).await?),
        None => None,
    };
    Ok(Effective::resolve(&user, project.as_deref()))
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

/// Validates and stores `value` for `key` in `scope`. Returns whether it changed.
pub async fn set(
    store: &dyn Store,
    now: OffsetDateTime,
    scope: SettingScope,
    key: &str,
    value: &Value,
) -> Result<bool, SettingsError> {
    let (spec, value) = check(scope, key, value)?;
    Ok(store
        .put_setting(scope, spec.key, Some(&value), HUMAN, now)
        .await?)
}

/// Clears `key` in `scope`, so it inherits again. Returns whether it changed.
pub async fn reset(
    store: &dyn Store,
    now: OffsetDateTime,
    scope: SettingScope,
    key: &str,
) -> Result<bool, SettingsError> {
    let spec = check_key(scope, key)?;
    Ok(store.put_setting(scope, spec.key, None, HUMAN, now).await?)
}
