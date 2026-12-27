//! The skills a session is served (docs/mcp-tools.md, `skill_get`): each source that applies
//! to the session's project, read at its pinned commit, less what the project turned off,
//! with a workspace lock (`source:<repo>` in `axle.toml`) winning over a disable, capped at
//! [`MAX_SKILLS`]. The project's own sources come first, so a cap or a name clash keeps them.
//!
//! Skill text comes from third-party repositories: every caller frames it as information.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::delivery::engine::github::GithubForge;
use crate::domain::Project;
use crate::service::sources::Skill;
use crate::shared::untrusted::{Source, Untrusted};
use crate::store::{AgentSource, ConfigSnapshot, SourceDisable, Store, StoreError};

/// The most skills one session is served.
pub const MAX_SKILLS: usize = 50;
/// The most characters of a description the skill list shows.
pub const DESCRIPTION_CHARS: usize = 160;
/// How long a read with a transient failure is served before it is read again.
const PARTIAL_TTL: Duration = Duration::from_secs(60);
/// Source commits kept in memory per process.
const CACHE_ENTRIES: usize = 64;

/// The start of the reason a source not read yet is dropped with (its read runs in the
/// background).
pub const NOT_READ_YET: &str = "not read yet";

/// What a project switches off: a whole source, or one skill by name.
pub const KIND_SOURCE: &str = "source";
pub const KIND_SKILL: &str = "skill";

/// What one source commit serves: its skills, and the external entries it refused because
/// they name no pinned commit.
#[derive(Debug, Clone, Default)]
pub struct SourceRead {
    pub skills: Vec<Skill>,
    pub unpinned: Vec<String>,
}

impl From<Vec<Skill>> for SourceRead {
    fn from(skills: Vec<Skill>) -> Self {
        Self {
            skills,
            unpinned: vec![],
        }
    }
}

/// A cached read and, for a partial one, when it expires.
type Entry = (Arc<SourceRead>, Option<Instant>);

/// The skills read from each source commit, in memory. A complete read of a commit never
/// goes stale (a new commit is a new key); a read where a file or an external repository
/// failed is kept only for [`PARTIAL_TTL`], then read again.
#[derive(Default)]
pub struct SkillCache {
    map: Mutex<HashMap<String, Entry>>,
    inflight: Mutex<HashSet<String>>,
}

/// A read's cache key: the commit, and whether it served pinned external entries only, so a
/// policy change between `auto` and `pin`/`review` selects the other read.
fn key(repo: &str, path: &str, commit: &str, pinned_only: bool) -> String {
    format!("{repo}\n{path}\n{commit}\n{pinned_only}")
}

fn key_of(source: &AgentSource) -> String {
    key(
        &source.repo,
        &source.path,
        commit_of(source),
        crate::service::sources::pinned_only(source),
    )
}

/// The commit a source is served at: the approved one when set, else the subscribed one.
pub fn commit_of(source: &AgentSource) -> &str {
    source.live_commit.as_deref().unwrap_or(&source.revision)
}

impl SkillCache {
    /// Stores the complete read of `repo` (under `path`) at `commit`, for a source whose
    /// policy is `pin` or `review` (`pinned_only`) or `auto`.
    pub fn insert(
        &self,
        repo: &str,
        path: &str,
        commit: &str,
        pinned_only: bool,
        read: impl Into<SourceRead>,
    ) {
        self.put(key(repo, path, commit, pinned_only), read.into(), None);
    }

    fn put(&self, k: String, read: SourceRead, expires: Option<Instant>) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        // shortcut: drops every entry when full; an LRU only if sources outgrow 64 commits.
        if map.len() >= CACHE_ENTRIES {
            map.clear();
        }
        map.insert(k, (Arc::new(read), expires));
    }

    fn get(&self, k: &str) -> Option<Arc<SourceRead>> {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let (read, expires) = map.get(k)?;
        if expires.is_some_and(|at| Instant::now() >= at) {
            return None;
        }
        Some(read.clone())
    }

    /// The read of `source` at its commit, from the cache only: this never waits on GitHub,
    /// so `/v1/context` stays well inside the hook's timeout. On a miss (or an expired
    /// partial read) it starts one background read, which fills the cache for a later call.
    pub fn load(
        self: &Arc<Self>,
        source: &AgentSource,
        forge: impl FnOnce() -> Arc<GithubForge>,
    ) -> Option<Arc<SourceRead>> {
        let k = key_of(source);
        if let Some(hit) = self.get(&k) {
            return Some(hit);
        }
        if !self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(k.clone())
        {
            return None;
        }
        let cache = Arc::clone(self);
        let forge = forge();
        let mut source = source.clone();
        source.revision = commit_of(&source).to_owned();
        tokio::spawn(async move {
            let read =
                crate::service::sources::fetch_served_layout(forge.transport(), &source).await;
            if let Ok(layout) = read {
                let expires = layout.incomplete.then(|| Instant::now() + PARTIAL_TTL);
                let unpinned = layout
                    .contents
                    .dropped
                    .iter()
                    .filter(|d| d.reason == crate::service::sources::UNPINNED_EXTERNAL)
                    .map(|d| d.path.clone())
                    .collect();
                cache.put(
                    k.clone(),
                    SourceRead {
                        skills: layout.contents.skills,
                        unpinned,
                    },
                    expires,
                );
            }
            cache
                .inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&k);
        });
        None
    }
}

/// One skill a session is served.
#[derive(Debug, Clone, Serialize)]
pub struct Served {
    pub name: String,
    pub description: String,
    /// The source's `owner/repo`.
    pub source: String,
    pub commit: String,
    /// `project` (a source for this project) or `workspace` (for every project).
    pub layer: &'static str,
    /// The workspace locks its source: a project cannot turn it off.
    pub locked: bool,
    #[serde(skip)]
    pub skill: Skill,
}

/// A skill or source a session is not served, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dropped {
    /// The skill's name, or for a whole source its `owner/repo`.
    pub name: String,
    pub source: String,
    pub reason: String,
}

/// What a session is served.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionSkills {
    pub skills: Vec<Served>,
    pub dropped: Vec<Dropped>,
    /// Disables the workspace's locks override, for the owner to clear.
    pub errors: Vec<String>,
}

/// The layer `source` is in for `project`, or `None` when it does not apply.
pub fn layer(source: &AgentSource, project: Option<&Project>) -> Option<&'static str> {
    if source.applies_to == serde_json::json!("all") {
        return Some("workspace");
    }
    let project = project?;
    let id = project.id.to_string();
    source
        .applies_to
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .any(|p| p == id || p == project.key)
        .then_some("project")
}

/// Whether Axle serves `source`'s skills at all: not an `install` source (the harness
/// installs it) and not a personal one (no session has a member yet). The official
/// marketplace is also held back until it is approved: see [`official_pending`].
pub fn servable(source: &AgentSource) -> bool {
    source.mode != "install" && !personal(source)
}

/// Whether `source` is for named members only (a non-empty audience).
pub fn personal(source: &AgentSource) -> bool {
    source.audience.as_array().is_some_and(|a| !a.is_empty())
}

/// Whether `source`, added in the UI or CLI, takes the place of a config-file source for the
/// same repo in `project`: it applies there and is not personal. An `install` one still
/// shadows, so the harness installs it and Axle does not also serve the file's copy.
pub fn shadows(source: &AgentSource, project: Option<&Project>) -> bool {
    layer(source, project).is_some() && !personal(source)
}

/// Whether `source` is Axle's official marketplace subscription (its stored origin) and its
/// pinned commit is not approved yet: nothing from it is enabled by default, and approving
/// its install card makes the commit live.
pub fn official_pending(source: &AgentSource) -> bool {
    source.origin.as_deref() == Some(crate::service::sources::ORIGIN_OFFICIAL)
        && source.live_commit.is_none()
}

/// Why `source` is or is not served, in words, for its mode column on the Agent context page.
pub fn mode_why(source: &AgentSource) -> &'static str {
    if official_pending(source) {
        "Official marketplace: nothing is served until you approve its pinned commit on Needs you"
    } else if personal(source) {
        "Personal source: not served until the workspace has members"
    } else {
        match source.mode.as_str() {
            "install" => {
                "The harness installs it after the owner's approval; Axle does not serve it"
            }
            "serve" => "Its skills are served to sessions",
            _ => {
                "Its self-contained skills are served; executable parts are dropped and wait for an install decision"
            }
        }
    }
}

/// A served skill's digest: the first 12 hex digits of the SHA-256 of its body and files, so
/// two commits serving the same text show the same digest.
pub fn digest(skill: &Skill) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(skill.body.as_bytes());
    for (path, text) in &skill.files {
        h.update([0]);
        h.update(path.as_bytes());
        h.update([0]);
        h.update(text.as_bytes());
    }
    h.finalize()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Records that `session` was served `x` (Skills spec §12): its source, commit and
/// [`digest`]. A repeat at the same commit keeps the first record.
pub async fn record_served(
    store: &dyn Store,
    session: crate::domain::SessionId,
    x: &Served,
    now: time::OffsetDateTime,
) -> Result<(), StoreError> {
    store
        .record_session_skill(&crate::store::SessionSkill {
            session,
            source: x.source.clone(),
            name: x.name.clone(),
            commit: x.commit.clone(),
            digest: digest(&x.skill),
            served_at: now,
        })
        .await
}

/// Whether the workspace repo's `lock` list names `repo` as `source:<repo>`.
pub fn locked(locks: &[String], repo: &str) -> bool {
    locks.iter().any(|l| {
        l.strip_prefix("source:")
            .is_some_and(|r| r.eq_ignore_ascii_case(repo))
    })
}

fn disabled(disables: &[SourceDisable], kind: &str, target: &str) -> bool {
    disables
        .iter()
        .any(|d| d.kind == kind && d.target == target)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

/// The ignored-disable error the UI and `whoami` show.
pub fn locked_error(kind: &str, target: &str, repo: &str) -> String {
    format!(
        "{kind} {target} is turned off for this project, but the workspace repo's axle.toml \
         locks source:{repo}: the disable is ignored"
    )
}

/// Resolves what a session in `project` is served from `sources` (with each one's skills,
/// `None` when not read yet), the project's `disables` and the workspace's `locks`.
pub fn resolve(
    project: Option<&Project>,
    sources: &[(AgentSource, Option<Arc<SourceRead>>)],
    disables: &[SourceDisable],
    locks: &[String],
) -> SessionSkills {
    let mut out = SessionSkills::default();
    let mut candidates = Vec::new();
    for (source, skills) in sources {
        let Some(layer) = layer(source, project) else {
            continue;
        };
        if !servable(source) {
            continue;
        }
        let lock = locked(locks, &source.repo);
        if disabled(disables, KIND_SOURCE, &source.repo) {
            if lock {
                out.errors
                    .push(locked_error(KIND_SOURCE, &source.repo, &source.repo));
            } else {
                out.dropped.push(Dropped {
                    name: source.repo.clone(),
                    source: source.repo.clone(),
                    reason: "turned off for this project".into(),
                });
                continue;
            }
        }
        let Some(read) = skills else {
            out.dropped.push(Dropped {
                name: source.repo.clone(),
                source: source.repo.clone(),
                reason: format!("{NOT_READ_YET}: its commit is being read in the background"),
            });
            continue;
        };
        for repo in &read.unpinned {
            out.dropped.push(Dropped {
                name: repo.clone(),
                source: source.repo.clone(),
                reason: crate::service::sources::UNPINNED_EXTERNAL.into(),
            });
        }
        for skill in read.skills.iter() {
            candidates.push((lock, layer, source, skill));
        }
    }
    // A locked source first (nothing shadows it), then the project's own, then the workspace's.
    candidates.sort_by_key(|(lock, layer, _, _)| (!lock, *layer != "project"));
    let mut taken: HashMap<String, String> = HashMap::new();
    for (lock, layer, source, skill) in candidates {
        let drop = |reason: String| Dropped {
            name: skill.name.clone(),
            source: source.repo.clone(),
            reason,
        };
        if !valid_name(&skill.name) {
            out.dropped.push(drop("invalid skill name".into()));
            continue;
        }
        if disabled(disables, KIND_SKILL, &skill.name) {
            if lock {
                let e = locked_error(KIND_SKILL, &skill.name, &source.repo);
                if !out.errors.contains(&e) {
                    out.errors.push(e);
                }
            } else {
                out.dropped.push(drop("turned off for this project".into()));
                continue;
            }
        }
        if let Some(winner) = taken.get(&skill.name) {
            out.dropped.push(drop(format!("shadowed by {winner}")));
            continue;
        }
        if out.skills.len() >= MAX_SKILLS {
            out.dropped
                .push(drop(format!("over the {MAX_SKILLS}-skill cap")));
            continue;
        }
        taken.insert(skill.name.clone(), source.repo.clone());
        out.skills.push(Served {
            name: skill.name.clone(),
            description: skill.description.clone(),
            source: source.repo.clone(),
            commit: commit_of(source).to_owned(),
            layer,
            locked: lock,
            skill: skill.clone(),
        });
    }
    out
}

/// The workspace repo's `lock` list.
pub async fn workspace_locks(store: &dyn Store) -> Result<Vec<String>, StoreError> {
    let live = store.live_config_snapshots().await?;
    Ok(crate::service::config_files::file_layers(&live, None)
        .workspace
        .map(|w| w.lock)
        .unwrap_or_default())
}

/// The applied config file of `project` (`None`: the workspace repo's `axle.toml`).
fn applied_file<'a>(
    live: &'a [ConfigSnapshot],
    project: Option<&Project>,
) -> Option<&'a ConfigSnapshot> {
    use crate::settings::ConfigFile;
    let file = if project.is_some() {
        ConfigFile::Repo
    } else {
        ConfigFile::Workspace
    };
    let id = project.map(|p| p.id.as_uuid());
    live.iter().find(|s| {
        s.state == crate::service::config_files::APPLIED
            && s.project_id == id
            && s.path == file.path()
    })
}

/// Every source one applied config file subscribes to (the workspace repo's `axle.toml` with
/// `None`, else `project`'s `.axle/config.toml`), as written: no applicability filter, so a
/// workspace entry for projects not registered yet is listed too. Each is pinned at the
/// commit its file names, as approved.
pub fn file_entries(live: &[ConfigSnapshot], project: Option<&Project>) -> Vec<AgentSource> {
    let Some(snap) = applied_file(live, project) else {
        return Vec::new();
    };
    let entries = snap
        .parsed_json
        .as_ref()
        .and_then(|p| p["sources"].as_array());
    entries
        .into_iter()
        .flatten()
        .map(|e| {
            let text = |k: &str| e[k].as_str().unwrap_or_default().to_string();
            let rev = text("rev");
            AgentSource {
                id: uuid::Uuid::nil(),
                repo: text("repo"),
                path: text("path"),
                reference: text("ref"),
                revision: rev.clone(),
                // Pinned: the file names the commit, and a change to it is a file change.
                policy: "pin".into(),
                mode: text("mode"),
                applies_to: e["applies_to"].clone(),
                audience: serde_json::json!([]),
                live_commit: Some(rev.clone()),
                seen_commit: Some(rev),
                license: None,
                behind_by: None,
                behind_of: None,
                // The file it comes from (`axle.toml` or `.axle/config.toml`), for the page.
                origin: Some(snap.path.clone()),
                auto_install: false,
                created_at: snap.created_at,
                updated_at: snap.created_at,
            }
        })
        .collect()
}

/// The sources the applied config files subscribe to (the workspace repo's `axle.toml`, then
/// `project`'s `.axle/config.toml`, each with its repo's own skills directory), and what the
/// project's file turns off. Only sources that apply to `project` are returned (with `None`,
/// only workspace-wide ones).
pub fn file_sources(
    live: &[ConfigSnapshot],
    project: Option<&Project>,
) -> (Vec<AgentSource>, Vec<SourceDisable>) {
    let repo = project.and_then(|p| applied_file(live, Some(p)));
    let mut sources: Vec<AgentSource> = Vec::new();
    let own = project
        .map(|p| file_entries(live, Some(p)))
        .unwrap_or_default();
    for source in file_entries(live, None).into_iter().chain(own) {
        // Applicability first: a workspace entry for other projects must not shadow
        // this project's own entry for the same repo.
        if layer(&source, project).is_none()
            || sources
                .iter()
                .any(|s| s.repo.eq_ignore_ascii_case(&source.repo))
        {
            continue;
        }
        sources.push(source);
    }
    let mut disables = Vec::new();
    if let (Some(p), Some(snap)) = (project, repo) {
        let context = snap.parsed_json.as_ref().map(|j| &j["context"]);
        for (key, kind) in [("disable", KIND_SOURCE), ("disable_skills", KIND_SKILL)] {
            let names = context.and_then(|c| c[key].as_array());
            for name in names
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                disables.push(SourceDisable {
                    project_id: p.id.as_uuid(),
                    kind: kind.into(),
                    target: name.into(),
                    created_at: snap.created_at,
                });
            }
        }
    }
    (sources, disables)
}

/// What a session in `project` is served now: reads the sources, the project's disables and
/// the workspace's locks, and each source's skills from `cache` (`forge` builds the GitHub
/// reader for a miss's background read). It never waits on GitHub.
pub async fn for_project(
    store: &dyn Store,
    cache: &Arc<SkillCache>,
    forge: impl Fn() -> Arc<GithubForge>,
    project: Option<&Project>,
) -> Result<SessionSkills, StoreError> {
    let live = store.live_config_snapshots().await?;
    let (from_files, file_disables) = file_sources(&live, project);
    let mut sources = store.list_sources().await?;
    sources.retain(|s| !official_pending(s));
    for s in from_files {
        // One source per repo: one added in the UI or CLI keeps its subscription, where it
        // applies to this project and is not personal.
        if !sources
            .iter()
            .any(|x| x.repo.eq_ignore_ascii_case(&s.repo) && shadows(x, project))
        {
            sources.push(s);
        }
    }
    if sources.is_empty() {
        return Ok(SessionSkills::default());
    }
    let mut disables = match project {
        Some(p) => store.source_disables(p.id.as_uuid()).await?,
        None => vec![],
    };
    disables.extend(file_disables);
    let locks = crate::service::config_files::file_layers(&live, None)
        .workspace
        .map(|w| w.lock)
        .unwrap_or_default();
    let mut read = Vec::with_capacity(sources.len());
    for source in sources {
        let wanted = layer(&source, project).is_some()
            && servable(&source)
            && (!disabled(&disables, KIND_SOURCE, &source.repo) || locked(&locks, &source.repo));
        let skills = if wanted {
            cache.load(&source, &forge)
        } else {
            None
        };
        read.push((source, skills));
    }
    Ok(resolve(project, &read, &disables, &locks))
}

/// `served`'s description as the list shows it: one line, framed as its source's words.
pub fn framed_description(served: &Served) -> String {
    Untrusted::new(source_frame(&served.source), &served.description).line(DESCRIPTION_CHARS)
}

/// A file of `served` (its body or another file's `text`), framed as its source's words at
/// its commit: what `skill_get` and the MCP Skills extension serve.
pub fn framed_text(served: &Served, text: &str) -> String {
    let from = format!(
        "{}@{}",
        served.source,
        &served.commit[..served.commit.len().min(7)]
    );
    Untrusted::new(source_frame(&from), text).frame()
}

/// The frame source for text from `repo`.
pub fn source_frame(repo: &str) -> Source<'_> {
    Source::Peer {
        from: repo,
        project: None,
        edited_by: None,
    }
}

/// The skill list as `whoami` returns it, descriptions framed.
pub fn to_json(s: &SessionSkills) -> serde_json::Value {
    serde_json::json!({
        "skills": s.skills.iter().map(|x| serde_json::json!({
            "name": x.name,
            "description": framed_description(x),
            "source": x.source,
            "commit": x.commit,
            "layer": x.layer,
            "locked": x.locked,
        })).collect::<Vec<_>>(),
        "dropped": s.dropped,
        "errors": s.errors,
    })
}

/// The skill list section the composed instructions end with, within `room` bytes; `None`
/// with no skills or when not even its heading fits.
pub fn section(s: &SessionSkills, room: usize) -> Option<String> {
    if s.skills.is_empty() {
        return None;
    }
    let head = "## Skills\n\nLoad one with the axle `skill_get` tool by name. Each \
                description is its source repository's words:";
    let more =
        |n: usize| format!("- …and {n} more: the axle `whoami` tool's `skills` lists every one.");
    let mut text = head.to_string();
    for (i, x) in s.skills.iter().enumerate() {
        let line = format!("\n- `{}`: {}", x.name, framed_description(x));
        let tail = s.skills.len() - i - 1;
        let reserve = if tail > 0 { more(tail).len() + 1 } else { 0 };
        if text.len() + line.len() + reserve > room {
            let rest = more(s.skills.len() - i);
            if text.len() + 1 + rest.len() > room {
                return (i > 0).then_some(text);
            }
            text.push('\n');
            text.push_str(&rest);
            return (text.len() <= room).then_some(text);
        }
        text.push_str(&line);
    }
    (text.len() <= room).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use time::OffsetDateTime;

    fn source(repo: &str, applies_to: serde_json::Value) -> AgentSource {
        AgentSource {
            id: uuid::Uuid::now_v7(),
            repo: repo.into(),
            path: String::new(),
            reference: "main".into(),
            revision: "a".repeat(40),
            policy: "review".into(),
            mode: "serve".into(),
            applies_to,
            audience: json!([]),
            live_commit: None,
            seen_commit: None,
            license: None,
            behind_by: None,
            behind_of: None,
            origin: None,
            auto_install: false,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn skill(name: &str) -> Skill {
        Skill {
            name: name.into(),
            description: format!("{name} description"),
            body: "Body.".into(),
            always: false,
            path: format!("skills/{name}/SKILL.md"),
            files: Default::default(),
        }
    }

    fn read(skills: Vec<Skill>) -> Arc<SourceRead> {
        Arc::new(skills.into())
    }

    fn project() -> Project {
        Project {
            id: crate::domain::ProjectId::new(),
            key: "github.com/acme/web".into(),
            display_name: "web".into(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            local_host: None,
            adopt_key: None,
            source: crate::domain::ProjectSource::Local,
            hidden_at: None,
            app_visible: None,
        }
    }

    fn off(p: &Project, kind: &str, target: &str) -> SourceDisable {
        SourceDisable {
            project_id: p.id.as_uuid(),
            kind: kind.into(),
            target: target.into(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn names(s: &SessionSkills) -> Vec<(&str, &str)> {
        s.skills
            .iter()
            .map(|x| (x.name.as_str(), x.source.as_str()))
            .collect()
    }

    #[test]
    fn project_sources_come_first_and_win_a_name_clash() {
        let p = project();
        let sources = [
            (
                source("acme/all", json!("all")),
                Some(read(vec![skill("review"), skill("deploy")])),
            ),
            (
                source("acme/web-only", json!([p.key])),
                Some(read(vec![skill("review")])),
            ),
            (
                source("acme/other", json!(["github.com/acme/other"])),
                Some(read(vec![skill("other")])),
            ),
        ];
        let s = resolve(Some(&p), &sources, &[], &[]);
        assert_eq!(
            names(&s),
            [("review", "acme/web-only"), ("deploy", "acme/all")]
        );
        assert_eq!(s.dropped[0].reason, "shadowed by acme/web-only");
        // Without a project only the workspace layer applies.
        assert_eq!(
            names(&resolve(None, &sources, &[], &[])),
            [("review", "acme/all"), ("deploy", "acme/all")]
        );
    }

    #[test]
    fn disables_stop_serving_unless_the_source_is_locked() {
        let p = project();
        let sources = [
            (
                source("acme/a", json!("all")),
                Some(read(vec![skill("one"), skill("two")])),
            ),
            (
                source("acme/b", json!("all")),
                Some(read(vec![skill("three")])),
            ),
        ];
        let disables = [off(&p, KIND_SOURCE, "acme/b"), off(&p, KIND_SKILL, "two")];
        let s = resolve(Some(&p), &sources, &disables, &[]);
        assert_eq!(names(&s), [("one", "acme/a")]);
        assert!(s.errors.is_empty());

        let locks = ["source:ACME/b".to_string(), "source:acme/a".to_string()];
        let s = resolve(Some(&p), &sources, &disables, &locks);
        assert_eq!(names(&s).len(), 3);
        assert_eq!(s.errors.len(), 2, "{:?}", s.errors);
        assert!(s.errors[0].contains("locks source:acme/b"));
    }

    #[test]
    fn a_locked_source_is_not_shadowed_and_the_cap_keeps_the_first() {
        let p = project();
        let many: Vec<Skill> = (0..60).map(|i| skill(&format!("s{i}"))).collect();
        let sources = [
            (
                source("acme/locked", json!("all")),
                Some(read(vec![skill("review")])),
            ),
            (
                source("acme/mine", json!([p.id.to_string()])),
                Some(read([vec![skill("review")], many].concat())),
            ),
        ];
        let locks = ["source:acme/locked".to_string()];
        let s = resolve(Some(&p), &sources, &[], &locks);
        assert_eq!(s.skills.len(), MAX_SKILLS);
        assert_eq!(s.skills[0].source, "acme/locked");
        assert!(s.skills[0].locked);
        assert!(s.dropped.iter().any(|d| d.reason.contains("cap")));
    }

    #[test]
    fn install_personal_and_unread_sources_are_not_served() {
        let mut install = source("acme/install", json!("all"));
        install.mode = "install".into();
        let mut personal = source("acme/personal", json!("all"));
        personal.audience = json!(["someone"]);
        let unread = source("acme/unread", json!("all"));
        let has = Some(read(vec![skill("x")]));
        let s = resolve(
            None,
            &[(install, has.clone()), (personal, has), (unread, None)],
            &[],
            &[],
        );
        assert!(s.skills.is_empty());
        assert_eq!(s.dropped.len(), 1);
        assert_eq!(s.dropped[0].name, "acme/unread");
    }

    #[test]
    fn the_official_marketplace_waits_for_its_approved_commit() {
        let mut market = source("reyemtech/axle-plugins", json!("all"));
        // Not marked: an ordinary source, whatever the setting names.
        assert!(!official_pending(&market));
        market.origin = Some("official".into());
        assert!(official_pending(&market));
        assert!(mode_why(&market).starts_with("Official marketplace"));
        market.live_commit = Some("a".repeat(40));
        assert!(!official_pending(&market));
    }

    #[test]
    fn the_section_fits_its_room_and_frames_descriptions() {
        let p = project();
        let skills: Vec<Skill> = (0..40).map(|i| skill(&format!("s{i}"))).collect();
        let s = resolve(
            Some(&p),
            &[(source("acme/a", json!("all")), Some(read(skills)))],
            &[],
            &[],
        );
        let whole = section(&s, usize::MAX).unwrap();
        assert!(whole.contains("- `s39`: [axl from acme/a] s39 description ("));
        let cut = section(&s, 600).unwrap();
        assert!(cut.len() <= 600);
        assert!(cut.contains("more: the axle `whoami` tool"));
        assert_eq!(section(&s, 10), None);
        assert_eq!(section(&SessionSkills::default(), 1000), None);
    }

    #[test]
    fn unpinned_external_entries_are_listed_as_dropped() {
        let read = Arc::new(SourceRead {
            skills: vec![skill("x")],
            unpinned: vec!["team/extra".into()],
        });
        let s = resolve(
            None,
            &[(source("acme/m", json!("all")), Some(read))],
            &[],
            &[],
        );
        assert_eq!(names(&s), [("x", "acme/m")]);
        assert_eq!(s.dropped[0].name, "team/extra");
        assert_eq!(
            s.dropped[0].reason,
            crate::service::sources::UNPINNED_EXTERNAL
        );
    }

    #[test]
    fn a_partial_read_expires_and_a_complete_one_does_not() {
        let cache = SkillCache::default();
        cache.put("k".into(), vec![skill("x")].into(), Some(Instant::now()));
        assert!(
            cache.get("k").is_none(),
            "an expired partial read is read again"
        );
        cache.put(
            "k".into(),
            vec![skill("x")].into(),
            Some(Instant::now() + PARTIAL_TTL),
        );
        assert!(cache.get("k").is_some());
        cache.insert("r", "", "c", true, vec![skill("x")]);
        assert!(cache.get(&key("r", "", "c", true)).is_some());
    }

    /// A GitHub that accepts connections and never answers: a miss must still return at once.
    #[tokio::test]
    async fn a_cold_source_never_blocks_the_caller() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let cache = Arc::new(SkillCache::default());
        let forge = || {
            Arc::new(GithubForge::new(
                api.clone(),
                Arc::new(crate::delivery::github::credentials::StaticToken(None)),
                Arc::new(crate::clock::SystemClock),
                crate::delivery::engine::github::GithubForgeOptions {
                    concurrency: 2,
                    budget_percent: None,
                },
            ))
        };
        let src = source("acme/slow", json!("all"));
        let started = std::time::Instant::now();
        assert!(cache.load(&src, forge).is_none());
        // A second call while the first read runs starts no other read and returns at once.
        assert!(cache.load(&src, forge).is_none());
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(cache.inflight.lock().unwrap().len(), 1);
        let s = resolve(None, &[(src, None)], &[], &[]);
        assert!(s.dropped[0].reason.starts_with("not read yet"));
        drop(listener);
    }

    #[tokio::test]
    async fn a_policy_switch_selects_the_other_read() {
        let cache = Arc::new(SkillCache::default());
        let mut src = source("acme/m", json!("all"));
        let commit = src.revision.clone();
        cache.insert("acme/m", "", &commit, true, vec![skill("pinned")]);
        cache.insert(
            "acme/m",
            "",
            &commit,
            false,
            vec![skill("pinned"), skill("child")],
        );
        // No miss below reaches the forge.
        let forge = || -> Arc<GithubForge> { unreachable!("served from the cache") };
        let names =
            |r: Arc<SourceRead>| r.skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(cache.load(&src, forge).unwrap()), ["pinned"]);
        src.policy = "auto".into();
        assert_eq!(names(cache.load(&src, forge).unwrap()), ["pinned", "child"]);
        src.policy = "pin".into();
        assert_eq!(names(cache.load(&src, forge).unwrap()), ["pinned"]);
    }
}
