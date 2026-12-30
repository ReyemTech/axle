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
use crate::domain::ProjectId;
use crate::events::{Event, EventBus};
use crate::service::config_files::{self, Applied, FetchedFile};
use crate::service::registry::{self, MANIFEST, MAX_MANIFEST_BYTES};
use crate::settings::{ConfigFile, MAX_CONFIG_FILE, SettingScope};
use crate::shared::links::RepoRef;
use crate::store::{
    ConfigBinding, ConfigBindingWrite, LEASE_LOST, ProjectConfigSyncFinish, Store, StoreError,
};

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
    #[error("GitHub App access or repository read is unavailable: {0}")]
    ProjectRepoUnreadable(String),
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
            Self::ProjectRepoUnreadable(_) => "forge",
            Self::Store(_) => "store",
        }
    }
}

/// What one sync did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncOutcome {
    pub commit: String,
    /// `unchanged`, `applied`, `refused`, `superseded` (rebound while it read), `busy`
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
        let every = self.every(unhealthy_every, now).await;
        let due = b.synced_at.is_none_or(|t| now - t >= every);
        if b.pending_commit.is_none() && !due {
            return Ok(None);
        }
        self.sync().await.map(Some)
    }

    /// How often a repo is read: [`FULL_EVERY`], or `unhealthy_every` while webhooks are
    /// unhealthy.
    async fn every(&self, unhealthy_every: Duration, now: time::OffsetDateTime) -> Duration {
        let healthy = crate::service::forge_webhooks::summary(&*self.store, "github", now)
            .await
            .is_ok_and(|s| s.healthy);
        crate::service::forge_webhooks::reconcile_interval(FULL_EVERY, unhealthy_every, healthy)
    }

    /// One pass over the projects' own repos (every [`POLL`], beside [`Self::tick`]): reads
    /// `.axle/config.toml` at the default branch's head of each GitHub project whose sync is
    /// due: a push to that branch queued it, or the last read is [`Self::every`] old. Each
    /// project's sync is a row of the effects queue (`PROJECT_CONFIG_SYNC`), leased for
    /// [`LEASE`] and fencing the snapshot it writes; a failed read is retried with the
    /// queue's backoff. What each sync did, per project.
    pub async fn tick_projects(
        &self,
        unhealthy_every: Duration,
    ) -> Result<Vec<(ProjectId, SyncOutcome)>, ConfigSyncError> {
        let projects: Vec<(ProjectId, RepoRef)> = self
            .store
            .list_projects()
            .await?
            .into_iter()
            .filter_map(|p| project_repo(&p.key).map(|r| (p.id, r)))
            .collect();
        let ids: Vec<ProjectId> = projects.iter().map(|(id, _)| *id).collect();
        let now = self.clock.now();
        // The interval that applies now, so rows scheduled while webhooks were healthy come
        // due on the shorter one once they are not.
        let every = self.every(unhealthy_every, now).await;
        let claimed = self
            .store
            .claim_project_config_syncs(&ids, PROJECT_BATCH, now - every, now + LEASE, now)
            .await?;
        if claimed.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for item in claimed {
            let Some(token) = item.lease_token else {
                continue;
            };
            let target = projects
                .iter()
                .find(|(id, _)| id.as_uuid().to_string() == item.effect_key);
            // A project that is gone or no longer on GitHub has nothing to read.
            let result = match target {
                Some((project, repo)) => self
                    .sync_project(*project, repo, &token.to_string())
                    .await
                    .map(|o| Some((*project, o))),
                None => Ok(None),
            };
            let now = self.clock.now();
            let failed = result.is_err();
            let error_message = result.as_ref().err().map(ToString::to_string);
            let next = if failed {
                now + crate::service::effects::EffectsService::backoff(item.attempts)
            } else {
                now + every
            };
            self.store
                .finish_project_config_sync(&ProjectConfigSyncFinish {
                    id: item.id,
                    token,
                    seen: item.payload_ref.clone(),
                    failed,
                    error_message,
                    next,
                    now,
                })
                .await?;
            match result {
                Ok(Some(o)) => out.push(o),
                Ok(None) => {}
                Err(e) => eprintln!("axl: config sync: project {}: {e}", item.effect_key),
            }
        }
        Ok(out)
    }

    /// Reads `project`'s `.axle/config.toml` (its presets and `.axle/skills/`) at the head
    /// of `repo`'s default branch and applies it as the project's layer, through the same
    /// checks and gates as the workspace file. A missing file clears the layer; a file that
    /// fails a check is refused whole and the last good layer stays.
    async fn sync_project(
        &self,
        project: ProjectId,
        repo: &RepoRef,
        fence: &str,
    ) -> Result<SyncOutcome, ConfigSyncError> {
        let commit = match crate::delivery::github::registry::resolve_commit(
            self.forge.transport(),
            repo,
            None,
        )
        .await
        {
            Ok(c) => c,
            // A repo the server cannot see may have lost App access. Keep the last good
            // snapshot and surface the read failure; a missing config file is handled below.
            Err(ObserveError::NotFound | ObserveError::MissingPermission { .. }) => {
                return Err(ConfigSyncError::ProjectRepoUnreadable(
                    "GitHub returned a not-found or permission response. Check that the GitHub App can access this repository.".into(),
                ));
            }
            Err(e) => return Err(e.into()),
        };
        let name = repo.to_string();
        let (config, _, presets, extras) =
            match read_files(&self.forge, repo, &name, &commit, false).await {
                Ok(x) => x,
                Err(ObserveError::NotFound) => {
                    return self.clear_project(project, &commit, fence).await;
                }
                Err(e) => return Err(e.into()),
            };
        let mut extras = extras.unwrap_or_else(|refusals| config_files::Extras {
            refusals,
            ..Default::default()
        });
        let text = std::str::from_utf8(&config.bytes).unwrap_or_else(|_| {
            extras
                .refusals
                .push(format!("{} is not UTF-8", ConfigFile::Repo.path()));
            ""
        });
        let file = FetchedFile {
            project: Some(project),
            commit: &commit,
            blob_sha: &config.blob_sha,
            text,
            trusted: false,
            fence: Some(fence),
        };
        self.apply_project(&file, &presets, &extras).await
    }

    /// A project repo without `.axle/config.toml`: its file layer becomes an empty file, so
    /// every value it set clears (a gated one through a pending change, as any edit). A
    /// project that never had a file stores nothing.
    async fn clear_project(
        &self,
        project: ProjectId,
        commit: &str,
        fence: &str,
    ) -> Result<SyncOutcome, ConfigSyncError> {
        let path = ConfigFile::Repo.path();
        let mine = |s: &crate::store::ConfigSnapshot| {
            s.project_id == Some(project.as_uuid()) && s.path == path
        };
        let had = self.store.live_config_snapshots().await?.iter().any(mine)
            || self
                .store
                .refused_config_snapshots()
                .await?
                .iter()
                .any(mine);
        if !had {
            return Ok(outcome(commit.to_string(), "unchanged", 0, Vec::new()));
        }
        let file = FetchedFile {
            project: Some(project),
            commit,
            blob_sha: EMPTY_REPO_FILE_BLOB,
            text: EMPTY_REPO_FILE,
            trusted: false,
            fence: Some(fence),
        };
        self.apply_project(&file, &[], &config_files::Extras::default())
            .await
    }

    async fn apply_project(
        &self,
        f: &FetchedFile<'_>,
        presets: &[(String, String)],
        extras: &config_files::Extras,
    ) -> Result<SyncOutcome, ConfigSyncError> {
        let applied = match config_files::apply_with_extras(
            &*self.store,
            self.clock.now(),
            f,
            presets,
            extras,
        )
        .await
        {
            Err(StoreError::NotFound(LEASE_LOST)) => {
                return Ok(outcome(f.commit.to_string(), "superseded", 0, Vec::new()));
            }
            r => r?,
        };
        if matches!(applied, Applied::Applied { .. })
            && let (Some(bus), Some(project)) = (&self.bus, f.project)
        {
            bus.emit(Event::settings_changed(
                SettingScope::Project(project),
                ConfigFile::Repo.path(),
            ))
            .await;
        }
        let commit = f.commit.to_string();
        Ok(match applied {
            Applied::Unchanged => outcome(commit, "unchanged", 0, Vec::new()),
            Applied::Applied { pending } => outcome(commit, "applied", pending, Vec::new()),
            Applied::Refused(errors) => outcome(commit, "refused", 0, errors),
        })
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
        let read = read_files(&self.forge, &repo, &b.repo, commit, true);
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

/// The most project syncs one pass takes; the rest wait for the next pass.
const PROJECT_BATCH: u32 = 10;
/// What a project repo without `.axle/config.toml` is read as, and its git blob SHA.
const EMPTY_REPO_FILE: &str = "version = 1\n";
const EMPTY_REPO_FILE_BLOB: &str = "d9914dfa61771d8523ac1bb864d520ea0f33303a";

fn outcome(
    commit: String,
    outcome: &'static str,
    pending: usize,
    errors: Vec<String>,
) -> SyncOutcome {
    SyncOutcome {
        commit,
        outcome,
        pending,
        errors,
    }
}

/// A project's GitHub repo, from its key (`github.com/<owner>/<name>[/...]`).
fn project_repo(key: &str) -> Option<RepoRef> {
    crate::shared::links::is_github_key(key)
        .then(|| crate::shared::links::repo_of_key(key))
        .flatten()
}

/// A push of `commit` to the default branch of `repo` (`owner/name`, any case): queues the
/// config sync of every project in that repo. Whether one was queued.
pub async fn queue_project_pushes(
    store: &dyn Store,
    repo: &str,
    commit: &str,
    now: time::OffsetDateTime,
) -> Result<bool, StoreError> {
    let mut queued = false;
    for p in store.list_projects().await? {
        if project_repo(&p.key).is_some_and(|r| r.to_string().eq_ignore_ascii_case(repo)) {
            store.queue_project_config_sync(p.id, commit, now).await?;
            queued = true;
        }
    }
    Ok(queued)
}

/// The git blob SHA of an empty file: what a config file that could not be read is stored as.
const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

/// A read whose config file is refused as content: an empty file and the reasons.
fn refused_read(errors: Vec<String>) -> ReadFiles {
    let empty = crate::delivery::github::registry::ForgeFile {
        blob_sha: EMPTY_BLOB.to_string(),
        bytes: Vec::new(),
    };
    (empty, None, Vec::new(), Err(errors))
}

/// What [`read_files`] returns: the config file, the registry index, the presets and the extras.
type ReadFiles = (
    crate::delivery::github::registry::ForgeFile,
    Option<crate::delivery::github::registry::ForgeFile>,
    Vec<(String, String)>,
    Result<config_files::Extras, Vec<String>>,
);

/// The files one sync reads at `commit`: the config file (`axle.toml`, or a project repo's
/// `.axle/config.toml`), the workspace repo's `axle-registry.toml`, the presets under
/// `.axle/presets/` and the [`read_extras`]. `NotFound`: the config file is missing.
async fn read_files(
    forge: &GithubForge,
    repo: &RepoRef,
    name: &str,
    commit: &str,
    workspace: bool,
) -> Result<ReadFiles, ObserveError> {
    let file = if workspace {
        ConfigFile::Workspace
    } else {
        ConfigFile::Repo
    };
    let config = match forge
        .read_file_at(repo, commit, file.path(), MAX_CONFIG_FILE)
        .await
    {
        Ok(f) => f,
        // Over the size limit or not decodable: the content is refused, not retried.
        Err(ObserveError::Query { messages }) => {
            let errors = messages
                .into_iter()
                .map(|m| format!("{}: {m}", file.path()))
                .collect();
            return Ok(refused_read(errors));
        }
        Err(ObserveError::Decode) => {
            return Ok(refused_read(vec![format!(
                "{}: the file could not be decoded",
                file.path()
            )]));
        }
        Err(e) => return Err(e),
    };
    let manifest = if !workspace {
        None
    } else {
        match forge
            .read_file_at(repo, commit, MANIFEST, MAX_MANIFEST_BYTES)
            .await
        {
            Ok(f) => Some(f),
            Err(ObserveError::NotFound) => None,
            Err(e) => return Err(e),
        }
    };
    let tree = match forge
        .list_directory_at(repo, commit, ".axle/presets", 1000)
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
            e.kind == "file" && e.path.starts_with(".axle/presets/") && e.path.ends_with(".toml")
        })
        .collect();
    if entries.len() > crate::settings::MAX_LOCAL_PRESETS {
        presets.push((".axle/presets/_invalid.toml".into(), "invalid = [".into()));
    } else {
        for entry in entries {
            let text = match forge
                .read_file_at(repo, commit, &entry.path, 16 * 1024)
                .await
            {
                Ok(file) => match std::str::from_utf8(&file.bytes) {
                    Ok(text) => text.to_string(),
                    Err(_) => "invalid = [".into(),
                },
                Err(ObserveError::NotFound | ObserveError::Query { .. }) => "invalid = [".into(),
                Err(e) => return Err(e),
            };
            presets.push((entry.path, text));
        }
    }
    let extras = read_extras(forge, repo, name, commit, workspace).await?;
    Ok((config, manifest, presets, extras))
}

fn repo_of(b: &ConfigBinding) -> Result<RepoRef, ConfigSyncError> {
    RepoRef::parse(&b.repo)
        .ok_or_else(|| ConfigSyncError::BadSpec(format!("bad bound repo {:?}", b.repo)))
}
