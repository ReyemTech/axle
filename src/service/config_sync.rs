//! The workspace config repo (spec `docs/superpowers/specs/2026-12-19-config-as-code-and-registry.md`,
//! sections 2 and 5): the owner binds one repository per scope, and its `axle.toml` (and an
//! optional `axle-registry.toml`) at the bound branch's head become the workspace layer.
//!
//! A push to the bound branch sets the binding's pending commit (`http::forge`); the
//! per-scope job reads the branch head within [`POLL`]. Every [`FULL_EVERY`], and on the
//! engine's reconcile interval while webhooks are unhealthy, it reads the head anyway (a
//! PAT-only setup has no webhook). Both go through
//! [`config_files::apply`]: an unchanged blob is a no-op, a file that fails any check is
//! refused whole and the last good snapshot stays, gated values wait as pending changes.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::clock::Clock;
use crate::delivery::engine::ObserveError;
use crate::delivery::engine::github::GithubForge;
use crate::events::{Event, EventBus};
use crate::service::config_files::{self, Applied, FetchedFile};
use crate::service::registry::{self, MANIFEST, MAX_MANIFEST_BYTES};
use crate::settings::{ConfigFile, MAX_CONFIG_FILE, SettingScope};
use crate::shared::links::RepoRef;
use crate::store::{ConfigBinding, ConfigBindingWrite, LEASE_LOST, Store, StoreError};

/// How long one sync may hold the binding before another may take over.
pub const LEASE: time::Duration = time::Duration::minutes(2);
/// How often the job looks for a pushed commit.
pub const POLL: Duration = Duration::from_secs(30);
/// How often the job reads the bound branch's head while webhooks are healthy.
pub const FULL_EVERY: Duration = Duration::from_secs(3600);

#[derive(Debug, thiserror::Error)]
pub enum ConfigSyncError {
    #[error("{0}")]
    BadSpec(String),
    #[error("no workspace config repo is bound; run `axl config bind owner/repo`")]
    NotBound,
    #[error("reading the config repo: {0}")]
    Forge(#[from] ObserveError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ConfigSyncError {
    /// The class the routes answer with.
    pub fn class(&self) -> &'static str {
        match self {
            Self::BadSpec(_) => "bad_spec",
            Self::NotBound => "not_bound",
            Self::Forge(_) => "forge",
            Self::Store(_) => "store",
        }
    }
}

/// What one sync did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncOutcome {
    pub commit: String,
    /// `unchanged`, `applied`, `refused`, `superseded` (rebound while it read) or `busy`
    /// (another sync holds the binding; `commit` is empty).
    pub outcome: &'static str,
    /// Changes the sync left waiting for the owner.
    pub pending: usize,
    pub errors: Vec<String>,
}

/// The binding, the workspace layer in force and what waits for the owner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigStatus {
    pub binding: Option<ConfigBinding>,
    /// The commit of the `axle.toml` in force.
    pub live_commit: Option<String>,
    /// Open pending changes of the workspace layer.
    pub pending_changes: usize,
}

pub struct ConfigSyncService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    forge: Arc<GithubForge>,
    bus: Option<EventBus>,
}

impl ConfigSyncService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, forge: Arc<GithubForge>) -> Self {
        Self {
            store,
            clock,
            forge,
            bus: None,
        }
    }

    /// Publishes `SettingsChanged` on `bus` after a sync changes the layer.
    pub fn with_events(mut self, bus: EventBus) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Binds `owner/repo` (its default branch unless `branch`), then syncs it once. The
    /// sync's failure is recorded on the binding, not returned: the binding stands.
    pub async fn bind(
        &self,
        spec: &str,
        branch: Option<&str>,
        trust_merges: bool,
    ) -> Result<ConfigStatus, ConfigSyncError> {
        let (repo, rev) =
            registry::parse_spec(spec).map_err(|e| ConfigSyncError::BadSpec(e.to_string()))?;
        if rev.is_some() {
            return Err(ConfigSyncError::BadSpec(
                "a config repo follows a branch; use --branch instead of @".into(),
            ));
        }
        let info =
            crate::delivery::github::registry::repo_info(self.forge.transport(), &repo).await?;
        let branch = match branch.map(str::trim) {
            Some(b) if !b.is_empty() => b.to_string(),
            _ => info.default_branch,
        };
        self.store
            .put_config_binding(&ConfigBindingWrite {
                repo_id: info.id,
                repo: info.full_name.to_ascii_lowercase(),
                branch,
                trust_merges,
                now: self.clock.now(),
            })
            .await?;
        if let Err(e) = self.sync().await {
            eprintln!("axl: config sync: {e}");
        }
        self.status().await
    }

    pub async fn status(&self) -> Result<ConfigStatus, ConfigSyncError> {
        let binding = self.store.get_config_binding().await?;
        let live_commit = self
            .store
            .live_config_snapshots()
            .await?
            .into_iter()
            .find(|s| s.project_id.is_none() && s.path == ConfigFile::Workspace.path())
            .map(|s| s.commit_sha);
        let pending_changes = self
            .store
            .open_pending_changes()
            .await?
            .iter()
            .filter(|c| c.subject.starts_with("workspace/"))
            .count();
        Ok(ConfigStatus {
            binding,
            live_commit,
            pending_changes,
        })
    }

    /// Reads the bound branch's head now. One sync runs at a time per binding (a lease of
    /// [`LEASE`]), so an older read never lands after a newer one; while another runs, the
    /// outcome is `busy`.
    pub async fn sync(&self) -> Result<SyncOutcome, ConfigSyncError> {
        let now = self.clock.now();
        let token = uuid::Uuid::new_v4().to_string();
        let Some(b) = self
            .store
            .claim_config_sync(&token, now + LEASE, now)
            .await?
        else {
            self.store
                .get_config_binding()
                .await?
                .ok_or(ConfigSyncError::NotBound)?;
            return Ok(SyncOutcome {
                commit: String::new(),
                outcome: "busy",
                pending: 0,
                errors: Vec::new(),
            });
        };
        let head = crate::delivery::github::registry::resolve_commit(
            self.forge.transport(),
            &repo_of(&b)?,
            Some(&b.branch),
        )
        .await;
        let head = match head {
            Ok(h) => h,
            Err(e) => {
                self.finish(&b, None, None, Some(&e.to_string())).await?;
                return Err(e.into());
            }
        };
        self.sync_at(&b, &head, b.pending_commit.as_deref()).await
    }

    /// One pass of the per-scope job (every [`POLL`]): syncs the branch head when a push is
    /// queued, or when the last sync is older than [`FULL_EVERY`] (`unhealthy_every` while
    /// webhooks are unhealthy). A push is a nudge, never the commit to read: webhooks can
    /// arrive out of order, so the head is always what is applied.
    pub async fn tick(
        &self,
        unhealthy_every: Duration,
    ) -> Result<Option<SyncOutcome>, ConfigSyncError> {
        let Some(b) = self.store.get_config_binding().await? else {
            return Ok(None);
        };
        let now = self.clock.now();
        let healthy = crate::service::forge_webhooks::summary(&*self.store, "github", now)
            .await
            .is_ok_and(|s| s.healthy);
        let every = crate::service::forge_webhooks::reconcile_interval(
            FULL_EVERY,
            unhealthy_every,
            healthy,
        );
        let due = b.synced_at.is_none_or(|t| now - t >= every);
        if b.pending_commit.is_none() && !due {
            return Ok(None);
        }
        self.sync().await.map(Some)
    }

    async fn finish(
        &self,
        b: &ConfigBinding,
        seen: Option<&str>,
        synced: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        self.store
            .finish_config_sync(
                b.sync_lease.as_deref().unwrap_or_default(),
                seen,
                synced,
                error,
                self.clock.now(),
            )
            .await
            .map(|_| ())
    }

    /// Reads `axle.toml` (and `axle-registry.toml`, if there) at `commit` and applies them.
    /// `seen` is the pending commit this pass takes off the queue.
    async fn sync_at(
        &self,
        b: &ConfigBinding,
        commit: &str,
        seen: Option<&str>,
    ) -> Result<SyncOutcome, ConfigSyncError> {
        let repo = repo_of(b)?;
        let read = async {
            let config = self
                .forge
                .read_file_at(&repo, commit, ConfigFile::Workspace.path(), MAX_CONFIG_FILE)
                .await?;
            let manifest = match self
                .forge
                .read_file_at(&repo, commit, MANIFEST, MAX_MANIFEST_BYTES)
                .await
            {
                Ok(f) => Some(f),
                Err(ObserveError::NotFound) => None,
                Err(e) => return Err(e),
            };
            let tree = match self
                .forge
                .list_directory_at(&repo, commit, ".axle/presets", 1000)
                .await
            {
                Ok(entries) => entries,
                Err(ObserveError::NotFound) => Vec::new(),
                Err(ObserveError::Query { messages })
                    if messages
                        .iter()
                        .any(|m| m.contains("directory exceeds the entry limit")) =>
                {
                    vec![crate::delivery::github::registry::TreeEntry {
                        path: ".axle/presets/_invalid.toml".into(),
                        kind: "file".into(),
                        sha: String::new(),
                        size: None,
                    }]
                }
                // GitHub rejects Contents API directory reads above its own entry limit
                // (as a permission-shaped response). The config file itself was already
                // read successfully, so refuse this oversized preset directory as content.
                Err(ObserveError::MissingPermission { .. }) => {
                    vec![crate::delivery::github::registry::TreeEntry {
                        path: ".axle/presets/_invalid.toml".into(),
                        kind: "file".into(),
                        sha: String::new(),
                        size: None,
                    }]
                }
                // A regular file at `.axle/presets` is returned as a Contents object rather
                // than a directory array. Refuse that path shape as preset content.
                Err(ObserveError::NotDirectory) => {
                    vec![crate::delivery::github::registry::TreeEntry {
                        path: ".axle/presets/_invalid.toml".into(),
                        kind: "file".into(),
                        sha: String::new(),
                        size: None,
                    }]
                }
                Err(e) => return Err(e),
            };
            let mut presets = Vec::new();
            let entries: Vec<_> = tree
                .into_iter()
                .filter(|e| {
                    e.kind == "file"
                        && e.path.starts_with(".axle/presets/")
                        && e.path.ends_with(".toml")
                })
                .collect();
            if entries.len() > crate::settings::MAX_LOCAL_PRESETS {
                presets.push((".axle/presets/_invalid.toml".into(), "invalid = [".into()));
            } else {
                for entry in entries {
                    let text = match self
                        .forge
                        .read_file_at(&repo, commit, &entry.path, 16 * 1024)
                        .await
                    {
                        Ok(file) => match std::str::from_utf8(&file.bytes) {
                            Ok(text) => text.to_string(),
                            Err(_) => "invalid = [".into(),
                        },
                        Err(ObserveError::NotFound | ObserveError::Query { .. }) => {
                            "invalid = [".into()
                        }
                        Err(e) => return Err(e),
                    };
                    presets.push((entry.path, text));
                }
            }
            let extras = read_extras(&self.forge, &repo, &b.repo, commit, true).await?;
            Ok((config, manifest, presets, extras))
        };
        let (config, manifest, presets, extras) = match read.await {
            Ok(x) => x,
            Err(ObserveError::NotFound) => {
                // shortcut: a missing axle.toml keeps the last good layer; removing the
                // layer (a gated change) waits for a step that handles deletion.
                let errors = vec![format!("{} not found", ConfigFile::Workspace.path())];
                return self.refused(b, commit, seen, errors).await;
            }
            // Retried on the next pass: the pending commit stays queued.
            Err(e) => {
                self.finish(b, None, None, Some(&e.to_string())).await?;
                return Err(e.into());
            }
        };
        let Ok(text) = std::str::from_utf8(&config.bytes) else {
            let errors = vec![format!("{} is not UTF-8", ConfigFile::Workspace.path())];
            return self.refused(b, commit, seen, errors).await;
        };
        // The index is checked before the config applies: a bad one refuses the commit.
        // shortcut: a valid index is not stored yet; Registry 13+14 store it, in the same
        // fenced transaction as the config snapshot, when they give it a reader.
        match manifest
            .as_ref()
            .map(|m| registry::parse_index(&m.bytes))
            .transpose()
        {
            Ok(_) => {}
            Err(registry::RegistryError::Invalid(errors)) => {
                let errors = errors.into_iter().map(|e| format!("{MANIFEST}: {e}"));
                return self.refused(b, commit, seen, errors.collect()).await;
            }
            Err(e) => {
                return self
                    .refused(b, commit, seen, vec![format!("{MANIFEST}: {e}")])
                    .await;
            }
        };
        // Every write is fenced by this sync's lease, in the write's own transaction: once
        // the lease expired and another sync took it, or the repo was re-bound, nothing is
        // written and that sync applies instead.
        let fence = b.sync_lease.as_deref();
        let lost = |e: &StoreError| matches!(e, StoreError::NotFound(LEASE_LOST));
        let superseded = SyncOutcome {
            commit: commit.to_string(),
            outcome: "superseded",
            pending: 0,
            errors: Vec::new(),
        };
        let now = self.clock.now();
        let extras = match extras {
            Ok(x) => x,
            Err(errors) => return self.refused(b, commit, seen, errors).await,
        };
        let applied = match config_files::apply_with_extras(
            &*self.store,
            now,
            &FetchedFile {
                project: None,
                commit,
                blob_sha: &config.blob_sha,
                text,
                trusted: b.trust_merges,
                fence,
            },
            &presets,
            &extras,
        )
        .await
        {
            Err(e) if lost(&e) => return Ok(superseded),
            r => r?,
        };
        if matches!(applied, Applied::Applied { .. })
            && let Some(bus) = &self.bus
        {
            bus.emit(Event::settings_changed(
                SettingScope::User,
                ConfigFile::Workspace.path(),
            ))
            .await;
        }
        let (outcome, pending, errors) = match applied {
            Applied::Unchanged => ("unchanged", 0, Vec::new()),
            Applied::Applied { pending } => ("applied", pending, Vec::new()),
            Applied::Refused(errors) => ("refused", 0, errors),
        };
        let error = (!errors.is_empty()).then(|| errors.join("; "));
        self.finish(b, seen, Some(commit), error.as_deref()).await?;
        Ok(SyncOutcome {
            commit: commit.to_string(),
            outcome,
            pending,
            errors,
        })
    }

    /// Records a commit whose files were refused; the last good layer stays.
    async fn refused(
        &self,
        b: &ConfigBinding,
        commit: &str,
        seen: Option<&str>,
        errors: Vec<String>,
    ) -> Result<SyncOutcome, ConfigSyncError> {
        self.finish(b, seen, Some(commit), Some(&errors.join("; ")))
            .await?;
        Ok(SyncOutcome {
            commit: commit.to_string(),
            outcome: "refused",
            pending: 0,
            errors,
        })
    }
}

/// The largest `instructions.md` read; `agent.instructions` caps the text it takes.
const MAX_INSTRUCTIONS_FILE: usize = 64 * 1024;
/// The most entries a repo's own skills directory may list.
const MAX_SKILL_DIRS: usize = 200;

/// Reads what sits beside a config file at `commit`: in the workspace repo `instructions.md`
/// and `skills/`, in a project's repo `.axle/skills/`. `Ok(Err(_))` refuses the commit as
/// content (a non-UTF-8 `instructions.md`, an oversized skills directory); `Err` is a
/// transient read failure, retried.
pub async fn read_extras(
    forge: &GithubForge,
    repo: &RepoRef,
    name: &str,
    commit: &str,
    workspace: bool,
) -> Result<Result<config_files::Extras, Vec<String>>, ObserveError> {
    let mut extras = config_files::Extras::default();
    if workspace {
        match forge
            .read_file_at(repo, commit, "instructions.md", MAX_INSTRUCTIONS_FILE)
            .await
        {
            Ok(f) => match String::from_utf8(f.bytes) {
                Ok(text) => extras.instructions = Some(text),
                Err(_) => return Ok(Err(vec!["instructions.md is not UTF-8".into()])),
            },
            Err(ObserveError::NotFound | ObserveError::NotDirectory) => {}
            Err(ObserveError::Query { messages }) => {
                return Ok(Err(messages
                    .into_iter()
                    .map(|m| format!("instructions.md: {m}"))
                    .collect()));
            }
            Err(e) => return Err(e),
        }
    }
    let path = if workspace { "skills" } else { ".axle/skills" };
    let entries = match forge
        .list_directory_at(repo, commit, path, MAX_SKILL_DIRS)
        .await
    {
        Ok(entries) => entries,
        Err(ObserveError::NotFound | ObserveError::NotDirectory) => Vec::new(),
        Err(ObserveError::Query { .. } | ObserveError::MissingPermission { .. }) => {
            return Ok(Err(vec![format!(
                "{path}/ lists more than {MAX_SKILL_DIRS} entries"
            )]));
        }
        Err(e) => return Err(e),
    };
    if !entries.is_empty() {
        let mut listing: Vec<String> = entries
            .iter()
            .map(|e| format!("{}\0{}\0{}", e.path, e.kind, e.sha))
            .collect();
        listing.sort();
        extras.skills = Some(config_files::RepoSkills {
            repo: name.to_string(),
            path: path.to_string(),
            digest: registry::sha256_hex(listing.join("\n").as_bytes()),
        });
    }
    Ok(Ok(extras))
}

fn repo_of(b: &ConfigBinding) -> Result<RepoRef, ConfigSyncError> {
    RepoRef::parse(&b.repo)
        .ok_or_else(|| ConfigSyncError::BadSpec(format!("bad bound repo {:?}", b.repo)))
}
