//! Extension registries (`docs/extensions.md`; spec
//! `docs/superpowers/specs/2026-12-19-config-as-code-and-registry.md`, section 7).
//!
//! A registry is a forge repository read at one commit: `add owner/repo[@rev]` resolves the
//! revision to a commit, reads `axle-registry.toml` there through the forge, validates it,
//! computes each entry's checksum and stores the result as a `valid` config snapshot whose
//! `source_id` is the registry's id. Adding one installs nothing. A refresh reads again at
//! the same revision and refuses an entry whose checksum changed under the same version.
//! Every change appends an `extension_audit` row.

use std::collections::{BTreeMap, HashSet};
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
    ConfigBlobWrite, ExtensionApproval, ExtensionApprovalWrite, ExtensionAudit,
    ExtensionAuditWrite, ExtensionRegistry, ExtensionRegistryWrite, RegistryReadOutcome,
    RegistryReadWrite, Store, StoreError,
};

/// The index file at a registry repository's root.
pub const MANIFEST: &str = "axle-registry.toml";
/// The largest index read.
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// The most entries one index may list.
pub const MAX_ENTRIES: usize = 500;

pub mod packs;
pub mod remote;
pub mod rules;

const KINDS: &[&str] = &[
    "tier-preset",
    "settings",
    "prices",
    "check-rules",
    "rule",
    "fact",
    "action",
    "mcp-tool",
    "event-sink",
    "task-source",
    "link",
    "skill-source",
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
    "remote.action",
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

/// Approved static link entries for a project's current registry revisions.
/// Registry content remains untrusted, so only enabled, checksum-matching approvals and
/// HTTPS targets are returned to the UI.
pub async fn approved_links(store: &dyn Store, project_id: Uuid) -> Result<Vec<Entry>, StoreError> {
    let approvals = store.extension_approvals(project_id).await?;
    let approvals: std::collections::HashSet<_> = approvals
        .into_iter()
        .filter(|a| a.state == "enabled")
        .map(|a| (a.registry_id, a.name, a.version, a.checksum))
        .collect();
    if approvals.is_empty() {
        return Ok(Vec::new());
    }
    let approved_registries: HashSet<_> = approvals
        .iter()
        .map(|(registry_id, ..)| *registry_id)
        .collect();
    let mut entries = Vec::new();
    for registry in store.list_extension_registries().await? {
        if registry.state != "active" || !approved_registries.contains(&registry.id) {
            continue;
        }
        let Some(commit) = registry.commit_sha.as_deref() else {
            continue;
        };
        let Some(snapshot) = store.latest_config_snapshot(registry.id, commit).await? else {
            continue;
        };
        let Some(parsed) = snapshot.parsed_json else {
            continue;
        };
        let Ok(parsed) = serde_json::from_value::<Parsed>(parsed) else {
            continue;
        };
        entries.extend(parsed.entries.into_iter().filter(|entry| {
            entry.kind == "link"
                && entry.source.as_deref().is_some_and(|href| {
                    reqwest::Url::parse(href).is_ok_and(|url| url.scheme() == "https")
                })
                && approvals.contains(&(
                    registry.id,
                    entry.name.clone(),
                    entry.version.clone(),
                    entry.checksum.clone(),
                ))
        }));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.version.cmp(&b.version)));
    Ok(entries)
}

impl Entry {
    /// A `skill-source` entry's field `key`, as written (empty when absent).
    pub(crate) fn text(&self, key: &str) -> &str {
        self.fields
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    }

    /// A `skill-source` entry's `repo @ rev`, with its path when it names one.
    pub fn skill_source_line(&self) -> Option<String> {
        (self.kind == "skill-source").then(|| {
            let path = self.text("path").trim_matches('/');
            let at = format!("{} @ {}", self.text("repo"), self.text("rev"));
            if path.is_empty() {
                at
            } else {
                format!("{at} ({path})")
            }
        })
    }
}

/// The approved entry itself, found by name, version and checksum in any read of registry
/// `registry_id` (so an entry a refresh changed or dropped still resolves, however long ago).
/// `None`: no read holds it.
pub async fn approved_entry(
    store: &dyn Store,
    registry_id: Uuid,
    name: &str,
    version: &str,
    checksum: &str,
) -> Result<Option<Entry>, StoreError> {
    Ok(store
        .registry_entry_read(registry_id, name, version, checksum)
        .await?
        .and_then(|s| s.parsed_json)
        .and_then(|v| serde_json::from_value::<Parsed>(v).ok())
        .and_then(|p| {
            p.entries
                .into_iter()
                .find(|e| e.name == name && e.version == version && e.checksum == checksum)
        }))
}

/// The repository an approved `skill-source` entry subscribed, spelled as the matching
/// subscription stores it (case-insensitively; the entry's own spelling when none is
/// subscribed). `None` for any other kind.
pub async fn skill_source_repo(
    store: &dyn Store,
    entry: &Entry,
) -> Result<Option<String>, StoreError> {
    if entry.kind != "skill-source" {
        return Ok(None);
    }
    let repo = entry.text("repo").to_owned();
    Ok(Some(
        store
            .list_sources()
            .await?
            .into_iter()
            .find(|s| s.repo.eq_ignore_ascii_case(&repo))
            .map_or(repo, |s| s.repo),
    ))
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
    #[error("the registry was added again at another revision while it was refreshed")]
    Superseded,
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
            Self::Superseded => "superseded",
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
pub(crate) fn canonical(v: &serde_json::Value) -> serde_json::Value {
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

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn valid_name(name: &str) -> bool {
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
        // A declarative rule is checked here, so one that cannot run is never approved.
        if kind == "rule"
            && let Some(fields) = json.as_object()
        {
            use crate::delivery::engine::decide::registry_rule::{check_permission, parse_rule};
            let words: Vec<&str> = permissions.iter().map(String::as_str).collect();
            if let Err(why) =
                parse_rule(fields).and_then(|(_, action)| check_permission(&action, &words))
            {
                fail(&why);
            }
        }
        // A skill source names exactly what enabling it subscribes to: the commit is part of
        // its checksum, so an approval pins that commit.
        if kind == "skill-source" {
            if !s("repo").is_some_and(|r| RepoRef::parse(&r).is_some()) {
                fail("a skill-source needs repo = \"owner/repo\"");
            }
            if !s("rev").is_some_and(|r| r.len() == 40 && r.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                fail("a skill-source needs rev, a full 40-character commit SHA");
            }
            for key in ["path", "ref"] {
                match json.get(key) {
                    None => {}
                    Some(serde_json::Value::String(v))
                        if key == "ref"
                            || crate::service::sources::safe_source_path(v.trim_matches('/')) => {}
                    Some(_) => fail(&format!("{key} must be a relative path in the repository")),
                }
            }
            if !matches!(
                json.get("mode").map(|m| m.as_str()),
                None | Some(Some("auto" | "serve" | "install"))
            ) {
                fail("mode must be auto, serve or install");
            }
        }
        // A sink's events are part of its checksum, so the approved set cannot change unseen.
        if kind == "event-sink" {
            let types = crate::events_public::TYPES;
            match json.get("events").and_then(|v| v.as_array()) {
                Some(list) if !list.is_empty() => {
                    let mut named = HashSet::new();
                    for v in list {
                        match v.as_str() {
                            Some(t) if !types.contains(&t) => {
                                fail(&format!("unknown event type {t:?}"))
                            }
                            Some(t) if !named.insert(t) => fail(&format!("duplicate event {t:?}")),
                            Some(_) => {}
                            None => fail("events must be a list of strings"),
                        }
                    }
                }
                _ => fail(&format!(
                    "an event sink needs events: a list of one or more of {}",
                    types.join(", ")
                )),
            }
        }
        // read_entries adds any pack file at this exact commit.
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
    tasks: Arc<crate::service::tasks::TaskService>,
    bus: crate::events::EventBus,
}

impl RegistryService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        forge: Arc<GithubForge>,
        tasks: Arc<crate::service::tasks::TaskService>,
        bus: crate::events::EventBus,
    ) -> Self {
        Self {
            store,
            clock,
            forge,
            tasks,
            bus,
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

    /// Reads and validates a pinned subscription without publishing it. Config review uses
    /// this to finish every remote read before the pending proposal is transactionally applied.
    pub async fn prepare_config_subscription(
        &self,
        spec: &str,
    ) -> Result<RegistryReadWrite, RegistryError> {
        let (repo, rev) = parse_spec(spec)?;
        let existing = self.find(&repo).await?;
        let commit = crate::delivery::github::registry::resolve_commit(
            self.forge.transport(),
            &repo,
            rev.as_deref(),
        )
        .await?;
        let file = self
            .forge
            .read_file_at(&repo, &commit, MANIFEST, MAX_MANIFEST_BYTES)
            .await?;
        let parsed = Parsed {
            entries: self.read_entries(&repo, &commit, &file.bytes).await?,
        };
        let now = self.clock.now();
        Ok(RegistryReadWrite {
            registry: ExtensionRegistryWrite {
                id: existing.map(|row| row.id).unwrap_or_else(Uuid::new_v4),
                forge: "github".into(),
                host: self.forge.host().to_string(),
                repo: repo.to_string(),
                commit_sha: Some(commit),
                rev,
                state: "active".into(),
                now,
            },
            refresh: false,
            blob: ConfigBlobWrite {
                sha: format!("sha256:{}", sha256_hex(&file.bytes)),
                content: file.bytes,
                created_at: now,
            },
            snapshot_id: Uuid::now_v7(),
            path: MANIFEST.into(),
            parsed_json: serde_json::to_value(parsed).unwrap_or_default(),
            history: HISTORY_READS,
        })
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
            let entries = self.read_entries(repo, &commit, &file.bytes).await?;
            Ok::<_, RegistryError>((commit, file, entries))
        };
        let (commit, file, entries) = match read.await {
            Ok(x) => x,
            Err(e) => {
                self.audit(audit_id, action, e.class(), actor).await?;
                return Err(e);
            }
        };
        let now = self.clock.now();
        let parsed = Parsed { entries };
        // One transaction checks the entries against every earlier read (a published
        // version never changes), stores the read and moves the registry: a failed or
        // racing read leaves nothing behind. A refresh moves only the commit, so a disable
        // that lands meanwhile wins; the revision is written only by a successful add.
        let outcome = self
            .store
            .publish_registry_read(&RegistryReadWrite {
                registry: ExtensionRegistryWrite {
                    id,
                    forge: "github".into(),
                    host: self.forge.host().to_string(),
                    repo: repo.to_string(),
                    commit_sha: Some(commit),
                    rev,
                    state: "active".into(),
                    now,
                },
                refresh,
                blob: ConfigBlobWrite {
                    sha: format!("sha256:{}", sha256_hex(&file.bytes)),
                    content: file.bytes,
                    created_at: now,
                },
                snapshot_id: Uuid::new_v4(),
                path: MANIFEST.into(),
                parsed_json: serde_json::to_value(&parsed).unwrap_or_default(),
                history: HISTORY_READS,
            })
            .await?;
        let registry = match outcome {
            RegistryReadOutcome::Published(r) => r,
            RegistryReadOutcome::ChecksumChanged(changed) => {
                self.audit(audit_id, action, "checksum_changed", actor)
                    .await?;
                return Err(RegistryError::ChecksumChanged(changed));
            }
            RegistryReadOutcome::Superseded => {
                self.audit(audit_id, action, "superseded", actor).await?;
                return Err(RegistryError::Superseded);
            }
            RegistryReadOutcome::NotFound => {
                self.audit(audit_id, action, "not_found", actor).await?;
                return Err(RegistryError::NotFound(repo.to_string()));
            }
        };
        self.audit(Some(registry.id), action, "ok", actor).await?;
        Ok(Self::view(registry, parsed))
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

    pub async fn approvals(
        &self,
        project_id: Uuid,
    ) -> Result<Vec<ExtensionApproval>, RegistryError> {
        Ok(self.store.extension_approvals(project_id).await?)
    }

    pub async fn list_audit(&self, limit: u32) -> Result<Vec<ExtensionAudit>, RegistryError> {
        Ok(self.store.extension_audit(limit).await?)
    }

    /// Approves exactly the manifest entry currently read from this registry revision.
    pub async fn approve(
        &self,
        project_id: Uuid,
        registry_id: Uuid,
        entry: &Entry,
        mode: &str,
        actor: &str,
    ) -> Result<(), RegistryError> {
        if !["shadow", "live"].contains(&mode) {
            return Err(RegistryError::BadSpec(
                "approval mode must be shadow or live".into(),
            ));
        }
        if entry.is_pack() {
            let r = self.current_pack(registry_id, entry).await?;
            if entry.has_settings() && mode != "shadow" {
                return Err(RegistryError::BadSpec(
                    "Review settings in the Registry tab before applying.".into(),
                ));
            }
            if entry.kind == "check-rules" {
                self.propose_rules(project_id.into(), &r, entry).await?;
            }
        }
        if entry.kind == "skill-source" {
            self.subscribe_skill_source(project_id, entry).await?;
        }
        self.store
            .put_extension_approval(&ExtensionApprovalWrite {
                project_id,
                registry_id,
                name: entry.name.clone(),
                version: entry.version.clone(),
                checksum: entry.checksum.clone(),
                permissions: serde_json::json!(entry.permissions),
                mode: mode.to_string(),
                state: "enabled".into(),
                now: self.clock.now(),
                // An approval re-pins: an `mcp-tool`'s tool list is hashed at its next connect.
                clears_pin: true,
            })
            .await?;
        self.audit_action(
            Some(project_id),
            Some(registry_id),
            Some(&entry.name),
            "extension.approved",
            actor,
        )
        .await?;
        Ok(())
    }

    /// The per-extension kill switch. Approval and its recorded permission set stay intact.
    pub async fn set_extension_state(
        &self,
        project_id: Uuid,
        registry_id: Uuid,
        name: &str,
        version: &str,
        state: &str,
        actor: &str,
    ) -> Result<(), RegistryError> {
        let approvals = self.store.extension_approvals(project_id).await?;
        let old = approvals
            .into_iter()
            .find(|a| a.registry_id == registry_id && a.name == name && a.version == version)
            .ok_or_else(|| RegistryError::NotFound(name.to_string()))?;
        if state == "enabled" {
            let list = self.list().await?;
            let entry = list
                .iter()
                .find(|r| r.id == registry_id && r.state == "active")
                .and_then(|r| {
                    r.entries.iter().find(|e| {
                        e.name == name && e.version == version && e.checksum == old.checksum
                    })
                })
                .ok_or_else(|| {
                    RegistryError::BadSpec("Review this extension again before enabling.".into())
                })?;
            if entry.kind == "check-rules" {
                let r = self.current_pack(registry_id, entry).await?;
                self.propose_rules(project_id.into(), &r, entry).await?;
            }
            if entry.kind == "skill-source" {
                self.subscribe_skill_source(project_id, entry).await?;
            }
        } else if let Some(repo) = {
            // A kill switch must not report success without knowing what it switches off.
            let entry = approved_entry(&*self.store, registry_id, name, version, &old.checksum)
                .await?
                .ok_or_else(|| {
                    RegistryError::BadSpec(format!(
                        "{name} {version}: no read of its registry holds the approved entry, so what it switches off is unknown"
                    ))
                })?;
            skill_source_repo(&*self.store, &entry).await?
        } {
            // The kill switch turns the subscription off for this project, as the Agent
            // context page's switch does, for the repo the approved entry names.
            self.store
                .set_source_disable(
                    project_id,
                    crate::service::skills::KIND_SOURCE,
                    &repo,
                    true,
                    self.clock.now(),
                )
                .await?;
        }
        self.store
            .put_extension_approval(&ExtensionApprovalWrite {
                project_id,
                registry_id,
                name: old.name.clone(),
                version: old.version.clone(),
                checksum: old.checksum,
                permissions: old.permissions,
                mode: old.mode,
                state: state.into(),
                now: self.clock.now(),
                // The switch never re-pins: a stopped `mcp-tool` needs a new approval.
                clears_pin: false,
            })
            .await?;
        self.audit_action(
            Some(project_id),
            Some(registry_id),
            Some(name),
            if state == "disabled" {
                "extension.disabled"
            } else {
                "extension.enabled"
            },
            actor,
        )
        .await?;
        Ok(())
    }

    /// Enabling a `skill-source` entry: the same subscription as a source added on the Agent
    /// context page, for this project, at the entry's commit (the approval pins its
    /// checksum), with its install card when the contents need one. A switch-off left from
    /// an earlier kill switch is lifted.
    async fn subscribe_skill_source(
        &self,
        project_id: Uuid,
        entry: &Entry,
    ) -> Result<(), RegistryError> {
        use crate::service::sources::Mode;
        let mode = match entry.text("mode") {
            "serve" => Mode::Serve,
            "install" => Mode::Install,
            _ => Mode::Auto,
        };
        let now = self.clock.now();
        let source = crate::service::sources::subscribe_pinned(
            &*self.store,
            self.forge.transport(),
            entry.text("repo"),
            entry.text("path").trim_matches('/'),
            entry.text("ref"),
            entry.text("rev"),
            mode,
            project_id,
            now,
        )
        .await?;
        self.store
            .set_source_disable(
                project_id,
                crate::service::skills::KIND_SOURCE,
                &source.repo,
                false,
                now,
            )
            .await?;
        Ok(())
    }

    async fn audit_action(
        &self,
        project_id: Option<Uuid>,
        registry_id: Option<Uuid>,
        name: Option<&str>,
        action: &str,
        actor: &str,
    ) -> Result<(), RegistryError> {
        self.store
            .append_extension_audit(&ExtensionAuditWrite {
                id: Uuid::now_v7(),
                project_id,
                registry_id,
                extension_name: name.map(str::to_string),
                action: action.into(),
                outcome: Some("ok".into()),
                actor: Some(actor.into()),
                created_at: self.clock.now(),
            })
            .await?;
        Ok(())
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

    /// A new signing secret for the registry's remote fact and action calls, sealed under
    /// `key`; the old one stops working at once. Returns `{repo, secret, fingerprint}`: the
    /// secret is shown this once.
    pub async fn rotate_secret(
        &self,
        spec: &str,
        key: &crate::delivery::seal::SecretKey,
        actor: &str,
    ) -> Result<serde_json::Value, RegistryError> {
        use crate::delivery::seal;
        let r = self.live(spec).await?;
        let secret = seal::new_secret();
        if !self
            .store
            .set_registry_secret(r.id, &seal::seal(key, secret.as_bytes()), self.clock.now())
            .await?
        {
            return Err(RegistryError::NotFound(r.repo));
        }
        self.audit(Some(r.id), "registry.secret_rotated", "ok", actor)
            .await?;
        Ok(serde_json::json!({
            "repo": r.repo,
            "secret": secret,
            "fingerprint": seal::fingerprint(&secret),
        }))
    }

    /// The registry's kill switch: it stays subscribed, and nothing from it runs.
    pub async fn disable(&self, spec: &str, actor: &str) -> Result<RegistryView, RegistryError> {
        self.set_state(spec, "disabled", "registry.disabled", actor)
            .await
    }

    pub async fn enable(&self, spec: &str, actor: &str) -> Result<RegistryView, RegistryError> {
        self.set_state(spec, "active", "registry.enabled", actor)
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
        let mut changed = Vec::new();
        crate::store::checksums_changed(
            &serde_json::json!({ "entries": a }),
            &serde_json::json!({ "entries": c }),
            &mut changed,
        );
        assert_eq!(changed, vec!["a.b 1".to_string()]);
    }
}
