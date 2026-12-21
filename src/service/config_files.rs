//! Config files as settings layers. A fetched `axle.toml` (the workspace repo) or
//! `.axle/config.toml` (a project's repo) is checked and stored as an append-only snapshot;
//! the newest applied snapshot of each is a layer [`Effective::resolve_layers`] reads.
//! Values are never copied into the `settings` table.
//!
//! A file that changes a gated key (`KeySpec::gated`), either way, opens a pending change
//! and the snapshot keeps the last applied value until the owner approves. A file that
//! fails any check is refused whole: its snapshot is stored as `refused` and the last
//! applied one stays in force.
//!
//! [`Effective::resolve_layers`]: crate::settings::Effective::resolve_layers

use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::ProjectId;
use crate::settings::{ConfigFile, FileLayer, FileLayers, parse_config, spec};
use crate::store::{
    ConfigBlobWrite, ConfigSnapshot, ConfigSnapshotWrite, PendingChangeWrite, SnapshotFileWrite,
    Store, StoreError, StoreResult,
};

/// A snapshot in force.
pub const APPLIED: &str = "applied";
/// A snapshot of a file that failed a check; it never becomes a layer.
pub const REFUSED: &str = "refused";
/// Who supersedes a pending change a newer file replaced.
const ACTOR: &str = "axle";

/// One fetched config file.
#[derive(Debug, Clone)]
pub struct FetchedFile<'a> {
    /// `None`: the workspace repo's `axle.toml`; a project: its repo's `.axle/config.toml`.
    pub project: Option<ProjectId>,
    pub commit: &'a str,
    pub blob_sha: &'a str,
    pub text: &'a str,
    /// The workspace binding trusts merges: its gated keys and locks apply at once. Ignored
    /// for a repo file.
    pub trusted: bool,
}

/// What [`apply`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// The live snapshot already has this blob.
    Unchanged,
    /// Refused whole, with every reason; the last applied snapshot stays.
    Refused(Vec<String>),
    /// Stored as the new layer; `pending` changes wait for the owner.
    Applied { pending: usize },
}

/// The file layers that apply to `project` (the workspace's alone for `None`).
pub fn file_layers(live: &[ConfigSnapshot], project: Option<ProjectId>) -> FileLayers {
    let find = |p: Option<ProjectId>| {
        let file = if p.is_some() {
            ConfigFile::Repo
        } else {
            ConfigFile::Workspace
        };
        live.iter()
            .find(|s| {
                s.state == APPLIED
                    && s.project_id == p.map(|p| p.as_uuid())
                    && s.path == file.path()
            })
            .map(layer_of)
    };
    FileLayers {
        workspace: find(None),
        repo: project.and_then(|p| find(Some(p))),
    }
}

fn layer_of(s: &ConfigSnapshot) -> FileLayer {
    let parsed = s.parsed_json.as_ref();
    FileLayer {
        commit: s.commit_sha.clone(),
        settings: parsed
            .and_then(|p| p.get("settings"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        lock: parsed
            .and_then(|p| p.get("lock"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|k| k.as_str().map(str::to_string))
            .collect(),
    }
}

/// The pending-change subject prefix of a layer: `workspace/` or `<project id>/`.
fn layer_name(project: Option<ProjectId>) -> String {
    project.map_or_else(|| "workspace".to_string(), |p| p.to_string())
}

/// Checks `f` and stores it as a snapshot (see the module docs). The caller publishes
/// `SettingsChanged` when the outcome is `Applied`.
pub async fn apply(
    store: &dyn Store,
    now: OffsetDateTime,
    f: &FetchedFile<'_>,
) -> StoreResult<Applied> {
    let file = if f.project.is_some() {
        ConfigFile::Repo
    } else {
        ConfigFile::Workspace
    };
    let live = store.live_config_snapshots().await?;
    let prev = live
        .iter()
        .find(|s| s.project_id == f.project.map(|p| p.as_uuid()) && s.path == file.path());
    if prev.is_some_and(|s| s.blob_sha.as_deref() == Some(f.blob_sha)) {
        return Ok(Applied::Unchanged);
    }
    store
        .put_config_blob(&ConfigBlobWrite {
            sha: f.blob_sha.to_string(),
            content: f.text.as_bytes().to_vec(),
            created_at: now,
        })
        .await?;
    let snapshot = |state: &str, parsed_json: Option<Value>, errors: Value| ConfigSnapshotWrite {
        id: Uuid::now_v7(),
        project_id: f.project.map(|p| p.as_uuid()),
        source_id: None,
        commit_sha: f.commit.to_string(),
        path: file.path().to_string(),
        blob_sha: Some(f.blob_sha.to_string()),
        parsed_json,
        errors,
        state: state.to_string(),
        created_at: now,
    };
    let parsed = match parse_config(file, f.text) {
        Ok(p) => p,
        Err(errors) => {
            let s = store
                .put_config_snapshot(&snapshot(REFUSED, None, json!(errors)))
                .await?;
            link_blob(store, &s, f.blob_sha).await?;
            return Ok(Applied::Refused(errors));
        }
    };
    let prev = prev.map(layer_of).unwrap_or_default();
    let trusted = f.trusted && file == ConfigFile::Workspace;
    // (kind, key, from, to) of each change that waits for the owner.
    let mut pending: Vec<(&str, String, Option<Value>, Option<Value>)> = Vec::new();
    let mut applied = Map::new();
    let mut keys: Vec<&String> = prev.settings.keys().chain(parsed.settings.keys()).collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        let (old, new) = (prev.settings.get(key), parsed.settings.get(key));
        let gated = !trusted && spec(key).is_some_and(|s| s.gated);
        let keep = if old != new && gated {
            pending.push(("setting", key.clone(), old.cloned(), new.cloned()));
            old
        } else {
            new
        };
        if let Some(v) = keep {
            applied.insert(key.clone(), v.clone());
        }
    }
    let lock = if prev.lock != parsed.lock && !trusted && file == ConfigFile::Workspace {
        pending.push((
            "lock",
            "lock".to_string(),
            Some(json!(prev.lock)),
            Some(json!(parsed.lock)),
        ));
        prev.lock
    } else {
        parsed.lock
    };
    let s = store
        .put_config_snapshot(&snapshot(
            APPLIED,
            Some(json!({"settings": applied, "lock": lock})),
            json!([]),
        ))
        .await?;
    link_blob(store, &s, f.blob_sha).await?;
    // This file replaces every change an older one of the same layer still asks for.
    let layer = layer_name(f.project);
    let prefix = format!("{layer}/");
    for old in store.open_pending_changes().await? {
        if old.subject.starts_with(&prefix) {
            match store
                .decide_pending_change(old.id, "superseded", ACTOR, now)
                .await
            {
                Ok(_) | Err(StoreError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
    }
    let count = pending.len();
    for (kind, key, from_value, to_value) in pending {
        store
            .create_pending_change(&PendingChangeWrite {
                id: Uuid::now_v7(),
                kind: kind.to_string(),
                subject: format!("{layer}/{key}"),
                from_value,
                to_value,
                snapshot_id: Some(s.id),
                created_at: now,
            })
            .await?;
    }
    Ok(Applied::Applied { pending: count })
}

async fn link_blob(store: &dyn Store, s: &ConfigSnapshot, blob_sha: &str) -> StoreResult<()> {
    store
        .put_snapshot_file(&SnapshotFileWrite {
            snapshot_id: s.id,
            path: s.path.clone(),
            blob_sha: blob_sha.to_string(),
        })
        .await
}
