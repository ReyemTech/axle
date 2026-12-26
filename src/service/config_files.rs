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
use crate::service::settings::{SettingsError, check_jobs};
use crate::settings::{
    ConfigFile, FileLayer, FileLayers, ParsedConfig, SettingScope, parse_config, spec,
};
use crate::store::{
    ConfigBlobWrite, ConfigSnapshot, ConfigSnapshotWrite, PendingChange, PendingChangeWrite, Store,
    StoreError, StoreResult,
};

/// A snapshot in force.
pub const APPLIED: &str = "applied";
/// A snapshot of a file that failed a check; it never becomes a layer.
pub const REFUSED: &str = "refused";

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
    /// The config sync's lease token: nothing is written once it no longer holds the
    /// binding (`Store::apply_config_snapshot`).
    pub fence: Option<&'a str>,
}

/// What a config sync read beside the file, at the same commit.
#[derive(Debug, Clone, Default)]
pub struct Extras {
    /// The workspace repo's `instructions.md`: becomes `agent.instructions` (gated).
    pub instructions: Option<String>,
    /// The repo's own skills directory (`skills/` in the workspace repo, `.axle/skills/` in
    /// a project's): served as a source of that repo, changes gated like `[[sources]]`.
    pub skills: Option<RepoSkills>,
    /// Why what was read beside the file refuses it whole (a project sync's non-UTF-8 file or
    /// oversized skills directory), so the refusal is stored like a parse error's.
    pub refusals: Vec<String>,
}

/// A repo's own skills directory at the synced commit.
#[derive(Debug, Clone)]
pub struct RepoSkills {
    /// `owner/repo`, as the binding or project link names it.
    pub repo: String,
    /// `skills` or `.axle/skills`.
    pub path: String,
    /// A digest of the directory's listing (entry names and git SHAs), so its content
    /// changes the value and an unchanged directory keeps its approved commit.
    pub digest: String,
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

/// Validate a config file with the server's registered setting metadata and project-aware
/// references. This is the side-effect-free path used by `axl config validate` and sync.
pub async fn validate(
    store: &dyn Store,
    project: Option<ProjectId>,
    file: ConfigFile,
    text: &str,
) -> StoreResult<Result<ParsedConfig, Vec<String>>> {
    match parse_config(file, text) {
        Ok(parsed) => check_references(store, project, parsed).await,
        Err(errors) => Ok(Err(errors)),
    }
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
    FileLayer::from_parsed(s.commit_sha.clone(), s.parsed_json.as_ref())
}

/// The pending-change subject prefix of a layer: `workspace/` or `<project id>/`.
fn layer_name(project: Option<ProjectId>) -> String {
    project.map_or_else(|| "workspace".to_string(), |p| p.to_string())
}

/// When a snapshot written after one made at `prev` is stamped: `now`, or just after `prev`
/// when another writer's clock ran ahead, so the newest by time is always the latest write.
fn after(prev: OffsetDateTime, now: OffsetDateTime) -> OffsetDateTime {
    now.max(prev + time::Duration::microseconds(1))
}

/// How often [`apply`] recomputes after another writer changed the live snapshot first.
const ATTEMPTS: usize = 5;

/// Checks `f` and stores it as a snapshot (see the module docs). The caller publishes
/// `SettingsChanged` when the outcome is `Applied`. Two applies of the same file never both
/// compare against the same live snapshot: the loser recomputes against the winner's.
pub async fn apply(
    store: &dyn Store,
    now: OffsetDateTime,
    f: &FetchedFile<'_>,
) -> StoreResult<Applied> {
    apply_with_extras(store, now, f, &[], &Extras::default()).await
}

/// Applies a repo config and its presets read from the same immutable commit.
pub async fn apply_with_presets(
    store: &dyn Store,
    now: OffsetDateTime,
    f: &FetchedFile<'_>,
    preset_files: &[(String, String)],
) -> StoreResult<Applied> {
    apply_with_extras(store, now, f, preset_files, &Extras::default()).await
}

/// Applies a config file with its presets and the [`Extras`] read from the same commit.
pub async fn apply_with_extras(
    store: &dyn Store,
    now: OffsetDateTime,
    f: &FetchedFile<'_>,
    preset_files: &[(String, String)],
    extras: &Extras,
) -> StoreResult<Applied> {
    for _ in 0..ATTEMPTS {
        if let Some(out) = attempt(store, now, f, preset_files, extras).await? {
            return Ok(out);
        }
    }
    Err(StoreError::LockTimedOut)
}

/// One [`apply`]; `None` when the live snapshot changed meanwhile.
async fn attempt(
    store: &dyn Store,
    now: OffsetDateTime,
    f: &FetchedFile<'_>,
    preset_files: &[(String, String)],
    extras: &Extras,
) -> StoreResult<Option<Applied>> {
    let file = if f.project.is_some() {
        ConfigFile::Repo
    } else {
        ConfigFile::Workspace
    };
    let live = store.live_config_snapshots().await?;
    let prev = live
        .iter()
        .find(|s| s.project_id == f.project.map(|p| p.as_uuid()) && s.path == file.path());
    let trusted = f.trusted && file == ConfigFile::Workspace;
    let preset_digest = {
        let mut files = preset_files.to_vec();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut bytes = files
            .iter()
            .map(|(path, text)| format!("{path}\0{text}\0"))
            .collect::<String>();
        // Only present extras join, so a file without them keeps its stored digest.
        if let Some(text) = &extras.instructions {
            bytes.push_str(&format!("instructions.md\0{text}\0"));
        }
        if let Some(k) = &extras.skills {
            bytes.push_str(&format!("{}\0{}\0{}\0", k.repo, k.path, k.digest));
        }
        for r in &extras.refusals {
            bytes.push_str(&format!("refused\0{r}\0"));
        }
        crate::service::registry::sha256_hex(bytes.as_bytes())
    };
    // The same blob under the same trust is a no-op; newly trusted, its held-back changes
    // apply.
    let trusted_then = |s: &ConfigSnapshot| {
        s.parsed_json
            .as_ref()
            .and_then(|p| p.get("trusted"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    // The layer's outstanding refusal: a file read now is stamped after it and after the live
    // snapshot, so a recovery always displaces it and refusals keep their order.
    let refused = store
        .refused_config_snapshots()
        .await?
        .into_iter()
        .find(|r| r.project_id == f.project.map(|p| p.as_uuid()) && r.path == file.path());
    let at = prev
        .map(|p| p.created_at)
        .max(refused.as_ref().map(|r| r.created_at))
        .map_or(now, |t| after(t, now));
    if let Some(prev) = prev.filter(|s| {
        s.blob_sha.as_deref() == Some(f.blob_sha)
            && trusted_then(s) == trusted
            && s.parsed_json
                .as_ref()
                .and_then(|p| p.get("local_presets_digest"))
                .and_then(Value::as_str)
                == Some(&preset_digest)
    }) {
        // The good file is back after a refused one (a revert): record it at its commit, so
        // the file error clears. Its values are the live ones already.
        if refused.is_none() {
            return Ok(Some(Applied::Unchanged));
        }
        let again = ConfigSnapshotWrite {
            id: Uuid::now_v7(),
            project_id: prev.project_id,
            source_id: None,
            commit_sha: f.commit.to_string(),
            path: prev.path.clone(),
            blob_sha: prev.blob_sha.clone(),
            parsed_json: prev.parsed_json.clone(),
            errors: json!([]),
            state: APPLIED.to_string(),
            created_at: at,
        };
        let written = store
            .apply_config_snapshot(&again, Some(prev.id), None, &[], f.fence)
            .await?;
        return Ok(written.map(|_| Applied::Unchanged));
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
        created_at: at,
    };
    // A refusal found while reading (the file unreadable) is the reason, not the empty text.
    let parsed = if extras.refusals.is_empty() {
        validate(store, f.project, file, f.text).await?
    } else {
        Err(extras.refusals.clone())
    };
    let parsed = parsed.and_then(|p| with_extras(p, f.project, extras));
    let parsed = match parsed {
        Ok(p) => p,
        Err(errors) => {
            store
                .apply_config_snapshot(
                    &snapshot(REFUSED, None, json!(errors)),
                    None,
                    None,
                    &[],
                    f.fence,
                )
                .await?;
            return Ok(Some(Applied::Refused(errors)));
        }
    };
    let old_registries = prev
        .as_ref()
        .and_then(|s| s.parsed_json.as_ref())
        .and_then(|p| p.get("registries"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let old_extensions = prev
        .as_ref()
        .and_then(|s| s.parsed_json.as_ref())
        .and_then(|p| p.get("extensions"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    // The rules the applied `live_rules` pinned so far, so a held edit still shows their text.
    let old_rules: Vec<Value> = prev
        .and_then(|s| s.parsed_json.as_ref())
        .into_iter()
        .flat_map(|p| [&p["pinned_rules"], &p["local_rules"]])
        .flat_map(|v| v.as_array().cloned().unwrap_or_default())
        .collect();
    let local_presets = {
        match crate::settings::parse_local_presets(preset_files) {
            Ok(presets) => json!(presets),
            Err(errors) => {
                store
                    .apply_config_snapshot(
                        &snapshot(REFUSED, None, json!(errors)),
                        None,
                        None,
                        &[],
                        f.fence,
                    )
                    .await?;
                return Ok(Some(Applied::Refused(errors)));
            }
        }
    };
    let old_local_presets = prev
        .as_ref()
        .and_then(|s| s.parsed_json.as_ref())
        .and_then(|p| p.get("local_presets"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let old_of = |key: &str| {
        prev.and_then(|s| s.parsed_json.as_ref())
            .and_then(|p| p.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let (old_sources, old_context) = (old_of("sources"), old_of("context"));
    let sources = file_sources_value(&parsed, f.project, f.commit, extras, &old_sources);
    let replaces = prev.map(|s| s.id);
    let prev = prev.map(layer_of).unwrap_or_default();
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
    let registry_value = json!(parsed.registries);
    let extension_value = parsed.extensions.clone();
    // Registry subscriptions and extension enables always need the owner's explicit review;
    // trusting workspace setting merges does not grant executable extension trust.
    let (applied_registries, applied_extensions) =
        if old_registries != registry_value || old_extensions != extension_value {
            if old_registries != registry_value {
                pending.push((
                    "registry_subscription",
                    "registry".to_string(),
                    Some(old_registries.clone()),
                    Some(registry_value),
                ));
            }
            if old_extensions != extension_value {
                pending.push((
                    "extension_enable",
                    "extensions".to_string(),
                    Some(old_extensions.clone()),
                    Some(extension_value),
                ));
            }
            (old_registries, old_extensions)
        } else {
            (registry_value, extension_value)
        };
    let applied_local_presets = if old_local_presets != local_presets {
        pending.push((
            "local_presets",
            "presets".to_string(),
            Some(old_local_presets.clone()),
            Some(local_presets.clone()),
        ));
        old_local_presets
    } else {
        local_presets
    };
    // Sources and disables always wait for the owner, even from a trusted workspace repo: they
    // decide what text every session is served.
    let mut gate = |kind: &'static str, old: Value, new: Value| {
        if (empty(&old) && empty(&new)) || old == new {
            return new;
        }
        pending.push((kind, kind.to_string(), Some(old.clone()), Some(new)));
        old
    };
    let applied_sources = gate("sources", old_sources, sources);
    let applied_context = gate("context", old_context, parsed.context.clone());
    let s = snapshot(
        APPLIED,
        Some(json!({
            "sources": applied_sources,
            "context": applied_context,
            "settings": applied,
            "lock": lock,
            "trusted": trusted,
            "registries": applied_registries,
            "extensions": applied_extensions,
            // Repo-local rules apply once merged: a rule acts only while `extensions.live_rules`,
            // which the owner reviews, pins its checksum.
            "pinned_rules": pinned_rules(&applied_extensions, &old_rules, &parsed.local_rules),
            "local_rules": parsed.local_rules,
            "local_presets": applied_local_presets,
            "local_presets_digest": preset_digest,
        })),
        json!([]),
    );
    let layer = layer_name(f.project);
    let changes: Vec<PendingChangeWrite> = pending
        .into_iter()
        .map(|(kind, key, from_value, to_value)| PendingChangeWrite {
            id: Uuid::now_v7(),
            kind: kind.to_string(),
            subject: format!("{layer}/{key}"),
            from_value,
            to_value,
            snapshot_id: Some(s.id),
            created_at: now,
        })
        .collect();
    // This file replaces every change an older one of the same layer still asks for.
    let written = store
        .apply_config_snapshot(&s, replaces, Some(&format!("{layer}/")), &changes, f.fence)
        .await?;
    Ok(written.map(|_| Applied::Applied {
        pending: changes.len(),
    }))
}

/// Where a pending change's subject (`workspace/<key>` or `<project id>/<key>`) points: the
/// layer's project (`None`: the workspace repo) and the key (`lock` for the lock list).
pub fn subject_of(subject: &str) -> Option<(Option<ProjectId>, &str)> {
    let (layer, key) = subject.split_once('/')?;
    let project = match layer {
        "workspace" => None,
        p => Some(p.parse().ok()?),
    };
    Some((project, key))
}

/// The text of each local rule `extensions.live_rules` pins, found in `old` (the rules an
/// earlier snapshot pinned or declared) or `new` (this file's). While an edit to a live rule
/// waits for the owner, the file's `local_rules` already hold the edited text, so this keeps
/// the text the owner approved for [`pinned_rule`] to show beside it.
fn pinned_rules(extensions: &Value, old: &[Value], new: &[Value]) -> Vec<Value> {
    let pins = extensions["live_rules"].as_object();
    pins.into_iter()
        .flatten()
        .filter_map(|(name, sum)| {
            new.iter()
                .chain(old)
                .find(|r| r["name"] == name.as_str() && r["checksum"] == *sum)
                .cloned()
        })
        .collect()
}

/// The text of local rule `name` at `checksum` in the applied repo file `parsed`: its
/// declared rules or the ones the applied `live_rules` pinned. `None`: not recorded (a file
/// stored before the pinned text was kept).
pub fn pinned_rule<'a>(parsed: &'a Value, name: &str, checksum: &Value) -> Option<&'a Value> {
    ["local_rules", "pinned_rules"]
        .iter()
        .flat_map(|k| parsed[*k].as_array().into_iter().flatten())
        .find(|r| r["name"] == name && r["checksum"] == *checksum)
}

/// The owner's decision on the open pending change `id`: approving writes its value into a
/// new applied snapshot of its layer (a copy of the live one, so the same file stays a
/// no-op on the next sync) and marks it approved in one transaction; rejecting marks it
/// rejected and keeps the value in force. `None` when it is not open (decided already, or
/// superseded by a newer file). The caller publishes `SettingsChanged` after an approval.
pub async fn decide(
    store: &dyn Store,
    now: OffsetDateTime,
    id: Uuid,
    approve: bool,
    actor: &str,
) -> StoreResult<Option<PendingChange>> {
    for _ in 0..ATTEMPTS {
        let open = store.open_pending_changes().await?;
        let Some(change) = open.into_iter().find(|c| c.id == id) else {
            return Ok(None);
        };
        if !approve {
            return match store
                .decide_pending_change(id, "rejected", actor, now)
                .await
            {
                Ok(c) => Ok(Some(c)),
                Err(StoreError::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            };
        }
        let Some((project, key)) = subject_of(&change.subject) else {
            return Err(StoreError::Corrupt(format!(
                "pending change subject {}",
                change.subject
            )));
        };
        let path = if project.is_some() {
            ConfigFile::Repo
        } else {
            ConfigFile::Workspace
        }
        .path();
        let live = store.live_config_snapshots().await?;
        let Some(prev) = live
            .iter()
            .find(|s| s.project_id == project.map(|p| p.as_uuid()) && s.path == path)
        else {
            return Ok(None);
        };
        let mut parsed = prev.parsed_json.clone().unwrap_or_else(|| json!({}));
        let to = change.to_value.clone();
        if change.kind == "local_presets" {
            parsed["local_presets"] = to.unwrap_or_else(|| json!({}));
        } else if change.kind == "lock" {
            parsed["lock"] = to.unwrap_or_else(|| json!([]));
        } else if change.kind == "sources" || change.kind == "context" {
            parsed[change.kind.as_str()] = to.unwrap_or(Value::Null);
        } else {
            if !parsed["settings"].is_object() {
                parsed["settings"] = json!({});
            }
            if let Some(settings) = parsed["settings"].as_object_mut() {
                match to {
                    Some(v) => settings.insert(key.to_string(), v),
                    None => settings.remove(key),
                };
            }
        }
        let s = ConfigSnapshotWrite {
            id: Uuid::now_v7(),
            project_id: prev.project_id,
            // The change it applies: an approval, not a fetched file (a refused newer file
            // stays a file error).
            source_id: Some(id),
            commit_sha: prev.commit_sha.clone(),
            path: path.to_string(),
            blob_sha: prev.blob_sha.clone(),
            parsed_json: Some(parsed),
            errors: json!([]),
            state: APPLIED.to_string(),
            created_at: after(prev.created_at, now),
        };
        match store.approve_pending_change(id, actor, &s, prev.id).await {
            Ok(true) => return Ok(Some(change)),
            Ok(false) => continue,
            Err(StoreError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Err(StoreError::LockTimedOut)
}

/// Whether a stored sources list or `[context]` value says nothing (missing, `null`, `[]`, or
/// only empty lists), so a file without them matches a snapshot stored before they existed.
fn empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.values().all(empty),
        _ => false,
    }
}

/// Folds `instructions.md` into `agent.instructions`, refusing a file that sets both, and
/// refuses a `[[sources]]` entry naming the repo whose own skills directory is read.
fn with_extras(
    mut parsed: ParsedConfig,
    project: Option<ProjectId>,
    extras: &Extras,
) -> Result<ParsedConfig, Vec<String>> {
    const KEY: &str = "agent.instructions";
    if let Some(text) = &extras.instructions
        && project.is_none()
    {
        if parsed.settings.contains_key(KEY) {
            return Err(vec![format!(
                "{KEY} is set in both axle.toml and instructions.md; keep one"
            )]);
        }
        let value = spec(KEY)
            .map(|s| s.validate(&json!(text)))
            .transpose()
            .map_err(|e| vec![format!("instructions.md: {e}")])?;
        if let Some(v) = value {
            parsed.settings.insert(KEY.to_string(), v);
        }
    }
    if let Some(k) = &extras.skills
        && parsed.sources.iter().any(|s| {
            s["repo"]
                .as_str()
                .is_some_and(|r| r.eq_ignore_ascii_case(&k.repo))
        })
    {
        return Err(vec![format!(
            "sources lists {}, the repo this file is in: put its skills under {}/ instead",
            k.repo, k.path
        )]);
    }
    Ok(parsed)
}

/// The sources a file subscribes to, as its snapshot stores them: each `[[sources]]` entry
/// (a repo file's applying to its own project) and the repo's own skills directory. That
/// directory keeps the commit it was approved at while its listing is unchanged.
fn file_sources_value(
    parsed: &ParsedConfig,
    project: Option<ProjectId>,
    commit: &str,
    extras: &Extras,
    old: &Value,
) -> Value {
    let applies_to = project.map_or_else(|| json!("all"), |p| json!([p.to_string()]));
    let mut out = parsed.sources.clone();
    for s in &mut out {
        if project.is_some() {
            s["applies_to"] = applies_to.clone();
        }
    }
    if let Some(k) = &extras.skills {
        let rev = old
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| {
                s["repo"] == k.repo.as_str()
                    && s["path"] == k.path.as_str()
                    && s["tree"] == k.digest.as_str()
            })
            .and_then(|s| s["rev"].as_str())
            .unwrap_or(commit);
        out.push(json!({
            "repo": k.repo,
            "path": k.path,
            "ref": "",
            "rev": rev,
            "mode": "serve",
            "tree": k.digest,
            "applies_to": applies_to,
        }));
    }
    json!(out)
}

/// The checks a value passes on the Settings page beyond its shape: `work.schedules` may
/// name only standing jobs of the file's own project (`settings::check_jobs`).
async fn check_references(
    store: &dyn Store,
    project: Option<ProjectId>,
    parsed: ParsedConfig,
) -> StoreResult<Result<ParsedConfig, Vec<String>>> {
    let scope = project.map_or(SettingScope::User, SettingScope::Project);
    for (key, value) in &parsed.settings {
        let Some(spec) = spec(key) else { continue };
        match check_jobs(store, scope, spec.key, value).await {
            Ok(()) => {}
            Err(SettingsError::Invalid(e)) => return Ok(Err(vec![e.to_string()])),
            Err(SettingsError::Store(e)) => return Err(e),
        }
    }
    Ok(Ok(parsed))
}
