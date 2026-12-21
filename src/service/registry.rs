//! Extension registries (`docs/extensions.md`; spec
//! `docs/superpowers/specs/2026-12-19-config-as-code-and-registry.md`, section 7).
//!
//! A registry is a forge repository read at one commit: `add owner/repo[@rev]` resolves the
//! revision to a commit, reads `axle-registry.toml` there through the forge, validates it,
//! computes each entry's checksum and stores the result as a `valid` config snapshot whose
//! `source_id` is the registry's id. Adding one installs nothing. A refresh reads again at
//! the same revision and refuses an entry whose checksum changed under the same version.
//! Every change appends an `extension_audit` row.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::clock::Clock;
use crate::delivery::engine::ObserveError;
use crate::delivery::engine::github::GithubForge;
use crate::shared::links::RepoRef;
use crate::store::{
    ConfigBlobWrite, ConfigSnapshotWrite, ExtensionAuditWrite, ExtensionRegistry,
    ExtensionRegistryWrite, SnapshotFileWrite, Store, StoreError,
};

/// The index file at a registry repository's root.
pub const MANIFEST: &str = "axle-registry.toml";
/// The largest index read.
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// The most entries one index may list.
pub const MAX_ENTRIES: usize = 500;

const KINDS: &[&str] = &[
    "tier-preset",
    "settings",
    "prices",
    "check-rules",
    "instructions",
    "rule",
    "fact",
    "action",
    "mcp-tool",
    "event-sink",
    "task-source",
    "link",
    "source",
];
/// Tier 3 kinds: the server calls their `source`, so it must pass the egress guard's
/// static checks (https, port 443, a `net:` permission for its host).
const REMOTE_KINDS: &[&str] = &["fact", "action", "mcp-tool", "event-sink", "task-source"];
const PERMISSIONS: &[&str] = &[
    "pr.read_meta",
    "pr.read_files",
    "pr.read_diff",
    "pr.comment",
    "pr.label",
    "task.note",
];

/// One validated index entry, with the checksum Axle computed for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    pub checksum: String,
    /// The kind's own fields (`set`, `when`, `action`, `events`, …), as written.
    #[serde(flatten)]
    pub fields: serde_json::Map<String, serde_json::Value>,
}

/// A registry as the routes and the CLI show it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryView {
    pub id: Uuid,
    pub host: String,
    pub repo: String,
    /// The revision it was added at; `None`: the default branch.
    pub rev: Option<String>,
    pub commit: Option<String>,
    /// `active`, `disabled` or `removed`.
    pub state: String,
    pub entries: Vec<Entry>,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("{0}")]
    BadSpec(String),
    #[error("no registry {0} is subscribed")]
    NotFound(String),
    #[error("reading the registry: {0}")]
    Forge(#[from] ObserveError),
    #[error("{MANIFEST} is invalid: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("entries changed without a new version: {}", .0.join(", "))]
    ChecksumChanged(Vec<String>),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl RegistryError {
    /// The class the routes answer with.
    pub fn class(&self) -> &'static str {
        match self {
            Self::BadSpec(_) => "bad_spec",
            Self::NotFound(_) => "not_found",
            Self::Forge(_) => "forge",
            Self::Invalid(_) => "invalid_index",
            Self::ChecksumChanged(_) => "checksum_changed",
            Self::Store(_) => "store",
        }
    }
}

/// Splits `owner/repo[@rev]`.
pub fn parse_spec(spec: &str) -> Result<(RepoRef, Option<String>), RegistryError> {
    let spec = spec.trim();
    let (repo, rev) = match spec.split_once('@') {
        Some((r, v)) if !v.is_empty() => (r, Some(v.to_string())),
        Some(_) => return Err(RegistryError::BadSpec("empty revision after @".into())),
        None => (spec, None),
    };
    let ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    match RepoRef::parse(repo) {
        Some(r) if ok(&r.owner) && ok(&r.name) => Ok((r, rev)),
        _ => Err(RegistryError::BadSpec(format!(
            "expected owner/repo[@rev], got {spec:?}"
        ))),
    }
}

/// Keys sorted at every level, so a checksum does not depend on the file's key order.
fn canonical(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(m) => serde_json::Value::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), canonical(v)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        serde_json::Value::Array(a) => serde_json::Value::Array(a.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn valid_name(name: &str) -> bool {
    let seg = |s: &str| {
        !s.is_empty()
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
    };
    name.len() <= 128 && name.split_once('.').is_some_and(|(o, n)| seg(o) && seg(n))
}

/// Parses and validates an index; every problem is reported, not only the first.
pub fn parse_index(bytes: &[u8]) -> Result<Vec<Entry>, RegistryError> {
    let bad = |m: String| RegistryError::Invalid(vec![m]);
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(bad(format!("larger than {MAX_MANIFEST_BYTES} bytes")));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| bad("not UTF-8".into()))?;
    let doc: toml::Table = toml::from_str(text).map_err(|e| bad(e.message().to_string()))?;
    if doc.get("version").and_then(toml::Value::as_integer) != Some(1) {
        return Err(bad("version must be 1".into()));
    }
    let raw = match doc.get("extension") {
        None => Vec::new(),
        Some(toml::Value::Array(a)) => a.clone(),
        Some(_) => return Err(bad("extension must be an array of tables".into())),
    };
    if raw.len() > MAX_ENTRIES {
        return Err(bad(format!("more than {MAX_ENTRIES} extensions")));
    }
    let mut errors = Vec::new();
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for (i, item) in raw.iter().enumerate() {
        let json = match serde_json::to_value(item) {
            Ok(v @ serde_json::Value::Object(_)) => canonical(&v),
            _ => {
                errors.push(format!("extension {}: not a table", i + 1));
                continue;
            }
        };
        let s = |k: &str| json.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let name = s("name").unwrap_or_default();
        let at = if name.is_empty() {
            format!("extension {}", i + 1)
        } else {
            name.clone()
        };
        let mut fail = |m: &str| errors.push(format!("{at}: {m}"));
        if !valid_name(&name) {
            fail("name must be <owner>.<name> in lower case");
        } else if !seen.insert(name.clone()) {
            fail("duplicate name");
        }
        let version = s("version").unwrap_or_default();
        if version.is_empty() || version.len() > 64 {
            fail("version is required");
        }
        let kind = s("kind").unwrap_or_default();
        if !KINDS.contains(&kind.as_str()) {
            fail(&format!("unknown kind {kind:?}"));
        }
        let permissions: Vec<String> = match json.get("permissions") {
            None => Vec::new(),
            Some(serde_json::Value::Array(a)) if a.iter().all(|v| v.is_string()) => a
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            Some(_) => {
                fail("permissions must be a list of strings");
                Vec::new()
            }
        };
        for p in &permissions {
            let net_ok = p
                .strip_prefix("net:")
                .is_some_and(|h| !h.is_empty() && !h.contains(['*', '/', ':', '@']));
            if !net_ok && !PERMISSIONS.contains(&p.as_str()) {
                fail(&format!("unknown permission {p:?}"));
            }
        }
        let source = s("source");
        if REMOTE_KINDS.contains(&kind.as_str()) {
            match &source {
                None => fail("a remote extension needs a source URL"),
                Some(url) => match crate::egress::check_url(url, &permissions) {
                    Err(e) => fail(&format!("source: {e}")),
                    // A literal address is checked now; a name is checked when it is called.
                    Ok((_, host)) => {
                        if let Ok(ip) = host.parse::<std::net::IpAddr>()
                            && !crate::egress::is_public(ip)
                        {
                            fail(&format!("source: {host} is not a public address"));
                        }
                    }
                },
            }
        } else if kind == "link"
            && !source
                .as_deref()
                .is_some_and(|u| u.to_ascii_lowercase().starts_with("https://"))
        {
            fail("a link needs an https source");
        }
        // shortcut: the checksum covers the entry's own fields; files an entry names in the
        // repo join it when packs (step 9) define that field.
        let checksum = format!("sha256:{}", sha256_hex(json.to_string().as_bytes()));
        let mut fields = json.as_object().cloned().unwrap_or_default();
        for k in [
            "name",
            "version",
            "description",
            "kind",
            "source",
            "permissions",
            "checksum",
        ] {
            fields.remove(k);
        }
        entries.push(Entry {
            name,
            version,
            description: s("description").unwrap_or_default(),
            kind,
            source,
            permissions,
            checksum,
            fields,
        });
    }
    if errors.is_empty() {
        Ok(entries)
    } else {
        Err(RegistryError::Invalid(errors))
    }
}

/// Entries that keep a name and version but whose checksum moved.
pub fn changed_checksums(before: &[Entry], after: &[Entry]) -> Vec<String> {
    let old: HashMap<(&str, &str), &str> = before
        .iter()
        .map(|e| ((e.name.as_str(), e.version.as_str()), e.checksum.as_str()))
        .collect();
    after
        .iter()
        .filter(|e| {
            old.get(&(e.name.as_str(), e.version.as_str()))
                .is_some_and(|c| *c != e.checksum)
        })
        .map(|e| format!("{} {}", e.name, e.version))
        .collect()
}

/// How many earlier reads of a registry a new read is checked against.
pub const HISTORY_READS: u32 = 200;

#[derive(Serialize, Deserialize, Default)]
struct Parsed {
    #[serde(default)]
    entries: Vec<Entry>,
}

pub struct RegistryService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    forge: Arc<GithubForge>,
}

impl RegistryService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, forge: Arc<GithubForge>) -> Self {
        Self {
            store,
            clock,
            forge,
        }
    }

    async fn find(&self, repo: &RepoRef) -> Result<Option<ExtensionRegistry>, RegistryError> {
        let host = self.forge.host();
        let repo = repo.to_string();
        Ok(self
            .store
            .list_extension_registries()
            .await?
            .into_iter()
            .find(|r| r.forge == "github" && r.host == host && r.repo == repo))
    }

    async fn live(&self, spec: &str) -> Result<ExtensionRegistry, RegistryError> {
        let (repo, _) = parse_spec(spec)?;
        match self.find(&repo).await? {
            Some(r) if r.state != "removed" => Ok(r),
            _ => Err(RegistryError::NotFound(repo.to_string())),
        }
    }

    /// The read the registry points at: a snapshot whose registry update never landed is
    /// at another commit and is not used.
    async fn parsed(&self, r: &ExtensionRegistry) -> Result<Parsed, RegistryError> {
        let Some(commit) = r.commit_sha.as_deref() else {
            return Ok(Parsed::default());
        };
        Ok(self
            .store
            .latest_config_snapshot(r.id, commit)
            .await?
            .and_then(|s| s.parsed_json)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    async fn audit(
        &self,
        registry: Option<Uuid>,
        action: &str,
        outcome: &str,
        actor: &str,
    ) -> Result<(), RegistryError> {
        self.store
            .append_extension_audit(&ExtensionAuditWrite {
                id: Uuid::new_v4(),
                project_id: None,
                registry_id: registry,
                extension_name: None,
                action: action.into(),
                outcome: Some(outcome.into()),
                actor: Some(actor.into()),
                created_at: self.clock.now(),
            })
            .await?;
        Ok(())
    }

    fn view(r: ExtensionRegistry, p: Parsed) -> RegistryView {
        RegistryView {
            id: r.id,
            host: r.host,
            repo: r.repo,
            rev: r.rev,
            commit: r.commit_sha,
            state: r.state,
            entries: p.entries,
            updated_at: r.updated_at,
        }
    }

    /// Subscribes this scope to `owner/repo[@rev]`, or reads an existing subscription again
    /// at `rev` and turns it back on.
    pub async fn add(&self, spec: &str, actor: &str) -> Result<RegistryView, RegistryError> {
        let (repo, rev) = parse_spec(spec)?;
        let existing = self.find(&repo).await?;
        self.read(&repo, rev, existing, false, actor).await
    }

    /// Reads a subscribed registry again at the revision it was added at.
    pub async fn refresh(&self, spec: &str, actor: &str) -> Result<RegistryView, RegistryError> {
        let current = self.live(spec).await?;
        let (repo, _) = parse_spec(spec)?;
        let rev = current.rev.clone();
        self.read(&repo, rev, Some(current), true, actor).await
    }

    async fn read(
        &self,
        repo: &RepoRef,
        rev: Option<String>,
        existing: Option<ExtensionRegistry>,
        refresh: bool,
        actor: &str,
    ) -> Result<RegistryView, RegistryError> {
        let action = if refresh {
            "registry.refreshed"
        } else {
            "registry.added"
        };
        let id = existing.as_ref().map(|r| r.id).unwrap_or_else(Uuid::new_v4);
        let audit_id = existing.as_ref().map(|r| r.id);
        let read = async {
            let commit = crate::delivery::github::registry::resolve_commit(
                self.forge.transport(),
                repo,
                rev.as_deref(),
            )
            .await?;
            let file = self
                .forge
                .read_file_at(repo, &commit, MANIFEST, MAX_MANIFEST_BYTES)
                .await?;
            let entries = parse_index(&file.bytes)?;
            Ok::<_, RegistryError>((commit, file, entries))
        };
        let (commit, file, entries) = match read.await {
            Ok(x) => x,
            Err(e) => {
                self.audit(audit_id, action, e.class(), actor).await?;
                return Err(e);
            }
        };
        // A published version never changes: check every earlier read of this registry,
        // so a version dropped and later republished with other content is refused too.
        if existing.is_some() {
            let mut changed = Vec::new();
            for s in self
                .store
                .config_snapshots_for_source(id, HISTORY_READS)
                .await?
            {
                let before: Parsed = s
                    .parsed_json
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                for c in changed_checksums(&before.entries, &entries) {
                    if !changed.contains(&c) {
                        changed.push(c);
                    }
                }
            }
            if !changed.is_empty() {
                self.audit(audit_id, action, "checksum_changed", actor)
                    .await?;
                return Err(RegistryError::ChecksumChanged(changed));
            }
        }
        let now = self.clock.now();
        let blob_sha = format!("sha256:{}", sha256_hex(&file.bytes));
        self.store
            .put_config_blob(&ConfigBlobWrite {
                sha: blob_sha.clone(),
                content: file.bytes,
                created_at: now,
            })
            .await?;
        let parsed = Parsed { entries };
        self.snapshot(id, &commit, &blob_sha, &parsed, now).await?;
        // The snapshot is written first and found by the registry's commit, so it is used
        // only once the registry points at it.
        let registry = if refresh {
            // Keeps the state: a disable or remove that landed during the read wins.
            match self
                .store
                .update_extension_registry(id, Some(&commit), None, now)
                .await?
            {
                Some(r) => r,
                None => return Err(RegistryError::NotFound(repo.to_string())),
            }
        } else {
            self.store
                .put_extension_registry(&ExtensionRegistryWrite {
                    id,
                    forge: "github".into(),
                    host: self.forge.host().to_string(),
                    repo: repo.to_string(),
                    commit_sha: Some(commit.clone()),
                    // Written only here, once the read succeeded, with the commit it resolved.
                    rev,
                    state: "active".into(),
                    now,
                })
                .await?
        };
        // Two first adds of one repo race with their own provisional ids, and the upsert
        // keeps the first row's: file this read under the id that won too.
        if registry.id != id {
            self.snapshot(registry.id, &commit, &blob_sha, &parsed, now)
                .await?;
        }
        self.audit(Some(registry.id), action, "ok", actor).await?;
        Ok(Self::view(registry, parsed))
    }

    /// Stores one read of the index as a `valid` snapshot of registry `id`.
    async fn snapshot(
        &self,
        id: Uuid,
        commit: &str,
        blob_sha: &str,
        parsed: &Parsed,
        now: OffsetDateTime,
    ) -> Result<(), RegistryError> {
        let snapshot = self
            .store
            .put_config_snapshot(&ConfigSnapshotWrite {
                id: Uuid::new_v4(),
                project_id: None,
                source_id: Some(id),
                commit_sha: commit.to_string(),
                path: MANIFEST.into(),
                blob_sha: Some(blob_sha.to_string()),
                parsed_json: Some(serde_json::to_value(parsed).unwrap_or_default()),
                errors: serde_json::json!([]),
                state: "valid".into(),
                created_at: now,
            })
            .await?;
        self.store
            .put_snapshot_file(&SnapshotFileWrite {
                snapshot_id: snapshot.id,
                path: MANIFEST.into(),
                blob_sha: blob_sha.to_string(),
            })
            .await?;
        Ok(())
    }

    /// Every subscription but removed ones, with the entries of its last good read.
    pub async fn list(&self) -> Result<Vec<RegistryView>, RegistryError> {
        let mut out = Vec::new();
        for r in self.store.list_extension_registries().await? {
            if r.state != "removed" {
                let p = self.parsed(&r).await?;
                out.push(Self::view(r, p));
            }
        }
        Ok(out)
    }

    async fn set_state(
        &self,
        spec: &str,
        state: &str,
        action: &str,
        actor: &str,
    ) -> Result<RegistryView, RegistryError> {
        let r = self.live(spec).await?;
        // Only the state: a refresh that lands meanwhile keeps its commit.
        let registry = self
            .store
            .update_extension_registry(r.id, None, Some(state), self.clock.now())
            .await?
            .ok_or_else(|| RegistryError::NotFound(r.repo.clone()))?;
        self.audit(Some(registry.id), action, "ok", actor).await?;
        let p = self.parsed(&registry).await?;
        Ok(Self::view(registry, p))
    }

    /// The registry's kill switch: it stays subscribed, and nothing from it runs.
    pub async fn disable(&self, spec: &str, actor: &str) -> Result<RegistryView, RegistryError> {
        self.set_state(spec, "disabled", "registry.disabled", actor)
            .await
    }

    /// Unsubscribes. The row and its history stay (approvals and the audit point at it).
    pub async fn remove(&self, spec: &str, actor: &str) -> Result<RegistryView, RegistryError> {
        self.set_state(spec, "removed", "registry.removed", actor)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs() {
        let (r, rev) = parse_spec("Acme/Registry@v1.2").unwrap();
        assert_eq!(r.to_string(), "acme/registry");
        assert_eq!(rev.as_deref(), Some("v1.2"));
        assert!(parse_spec("acme").is_err());
        assert!(parse_spec("acme/x/y").is_err());
        assert!(parse_spec("acme/x@").is_err());
        assert!(parse_spec("acme/..").is_err());
    }

    #[test]
    fn checksum_ignores_key_order() {
        let a = parse_index(b"version = 1\n[[extension]]\nname = \"a.b\"\nversion = \"1\"\nkind = \"settings\"\nset = { x = 1, y = 2 }\n").unwrap();
        let b = parse_index(b"version = 1\n[[extension]]\nkind = \"settings\"\nset = { y = 2, x = 1 }\nversion = \"1\"\nname = \"a.b\"\n").unwrap();
        assert_eq!(a[0].checksum, b[0].checksum);
        let c = parse_index(b"version = 1\n[[extension]]\nname = \"a.b\"\nversion = \"1\"\nkind = \"settings\"\nset = { x = 2 }\n").unwrap();
        assert_ne!(a[0].checksum, c[0].checksum);
        assert_eq!(changed_checksums(&a, &c), vec!["a.b 1".to_string()]);
    }
}
