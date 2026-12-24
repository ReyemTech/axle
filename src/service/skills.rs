//! The skills a session is served (docs/mcp-tools.md, `skill_get`): each source that applies
//! to the session's project, read at its pinned commit, less what the project turned off,
//! with a workspace lock (`source:<repo>` in `axle.toml`) winning over a disable, capped at
//! [`MAX_SKILLS`]. The project's own sources come first, so a cap or a name clash keeps them.
//!
//! Skill text comes from third-party repositories: every caller frames it as information.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;

use crate::delivery::engine::github::GithubForge;
use crate::domain::Project;
use crate::service::sources::{BUILT_IN_SOURCES, Skill};
use crate::shared::untrusted::{Source, Untrusted};
use crate::store::{AgentSource, SourceDisable, Store, StoreError};

/// The most skills one session is served.
pub const MAX_SKILLS: usize = 50;
/// The most characters of a description the skill list shows.
pub const DESCRIPTION_CHARS: usize = 160;
/// How long a session read waits for a source it has not read yet; a slower read goes on and
/// fills the cache for the next one.
const FETCH_WAIT: Duration = Duration::from_secs(2);
/// Source commits kept in memory per process.
const CACHE_ENTRIES: usize = 64;

/// What a project switches off: a whole source, or one skill by name.
pub const KIND_SOURCE: &str = "source";
pub const KIND_SKILL: &str = "skill";

/// The skills read from each source commit, in memory. A commit never changes, so an entry
/// never goes stale; a new commit is a new key.
#[derive(Default)]
pub struct SkillCache {
    map: Mutex<HashMap<String, Arc<Vec<Skill>>>>,
    inflight: Mutex<HashSet<String>>,
}

fn key(repo: &str, path: &str, commit: &str) -> String {
    format!("{repo}\n{path}\n{commit}")
}

/// The commit a source is served at: the approved one when set, else the subscribed one.
pub fn commit_of(source: &AgentSource) -> &str {
    source.live_commit.as_deref().unwrap_or(&source.revision)
}

impl SkillCache {
    /// Stores the skills of `repo` (under `path`) at `commit`.
    pub fn insert(&self, repo: &str, path: &str, commit: &str, skills: Vec<Skill>) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        // shortcut: drops every entry when full; an LRU only if sources outgrow 64 commits.
        if map.len() >= CACHE_ENTRIES {
            map.clear();
        }
        map.insert(key(repo, path, commit), Arc::new(skills));
    }

    fn get(&self, k: &str) -> Option<Arc<Vec<Skill>>> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(k)
            .cloned()
    }

    /// The skills of `source` at its commit: cached, else read from GitHub, waiting at most
    /// [`FETCH_WAIT`]. `None` while the read is still running or after it failed.
    pub async fn load(
        self: &Arc<Self>,
        source: &AgentSource,
        forge: impl FnOnce() -> Arc<GithubForge>,
    ) -> Option<Arc<Vec<Skill>>> {
        let k = key(&source.repo, &source.path, commit_of(source));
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
        let task = tokio::spawn(async move {
            let read =
                crate::service::sources::fetch_source_layout(forge.transport(), &source).await;
            if let Ok(layout) = read {
                cache.insert(
                    &source.repo,
                    &source.path,
                    &source.revision,
                    layout.contents.skills,
                );
            }
            cache
                .inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key(&source.repo, &source.path, &source.revision));
        });
        let _ = tokio::time::timeout(FETCH_WAIT, task).await;
        self.get(&k)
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
/// installs it), not a personal one (no session has a member yet), and not a built-in
/// marketplace (the owner turns those on per workspace, a later step).
pub fn servable(source: &AgentSource) -> bool {
    source.mode != "install"
        && source.audience.as_array().is_none_or(Vec::is_empty)
        && !BUILT_IN_SOURCES
            .iter()
            .any(|b| b.repo.eq_ignore_ascii_case(&source.repo))
}

/// Whether the workspace repo's `lock` list names `repo` as `source:<repo>`.
pub fn locked(locks: &[String], repo: &str) -> bool {
    locks.iter().any(|l| {
        l.strip_prefix("source:")
            .is_some_and(|r| r.eq_ignore_ascii_case(repo))
    })
}

fn disabled(disables: &[SourceDisable], kind: &str, target: &str) -> bool {
    disables.iter().any(|d| d.kind == kind && d.target == target)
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
    sources: &[(AgentSource, Option<Arc<Vec<Skill>>>)],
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
        let Some(skills) = skills else {
            out.dropped.push(Dropped {
                name: source.repo.clone(),
                source: source.repo.clone(),
                reason: "not read yet: its commit is being fetched".into(),
            });
            continue;
        };
        for skill in skills.iter() {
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

/// What a session in `project` is served now: reads the sources, the project's disables and
/// the workspace's locks, and each source's skills through `cache` (`forge` builds the
/// GitHub reader on a miss).
pub async fn for_project(
    store: &dyn Store,
    cache: &Arc<SkillCache>,
    forge: impl Fn() -> Arc<GithubForge>,
    project: Option<&Project>,
) -> Result<SessionSkills, StoreError> {
    let sources = store.list_sources().await?;
    if sources.is_empty() {
        return Ok(SessionSkills::default());
    }
    let disables = match project {
        Some(p) => store.source_disables(p.id.as_uuid()).await?,
        None => vec![],
    };
    let locks = workspace_locks(store).await?;
    let mut read = Vec::with_capacity(sources.len());
    for source in sources {
        let wanted = layer(&source, project).is_some()
            && servable(&source)
            && (!disabled(&disables, KIND_SOURCE, &source.repo) || locked(&locks, &source.repo));
        let skills = if wanted {
            cache.load(&source, &forge).await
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
    let more = |n: usize| {
        format!("- …and {n} more: the axle `whoami` tool's `skills` lists every one.")
    };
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
                Some(Arc::new(vec![skill("review"), skill("deploy")])),
            ),
            (
                source("acme/web-only", json!([p.key])),
                Some(Arc::new(vec![skill("review")])),
            ),
            (
                source("acme/other", json!(["github.com/acme/other"])),
                Some(Arc::new(vec![skill("other")])),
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
                Some(Arc::new(vec![skill("one"), skill("two")])),
            ),
            (
                source("acme/b", json!("all")),
                Some(Arc::new(vec![skill("three")])),
            ),
        ];
        let disables = [
            off(&p, KIND_SOURCE, "acme/b"),
            off(&p, KIND_SKILL, "two"),
        ];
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
                Some(Arc::new(vec![skill("review")])),
            ),
            (
                source("acme/mine", json!([p.id.to_string()])),
                Some(Arc::new([vec![skill("review")], many].concat())),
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
    fn install_personal_builtin_and_unread_sources_are_not_served() {
        let mut install = source("acme/install", json!("all"));
        install.mode = "install".into();
        let mut personal = source("acme/personal", json!("all"));
        personal.audience = json!(["someone"]);
        let builtin = source("reyemtech/axle-plugins", json!("all"));
        let unread = source("acme/unread", json!("all"));
        let has = Some(Arc::new(vec![skill("x")]));
        let s = resolve(
            None,
            &[
                (install, has.clone()),
                (personal, has.clone()),
                (builtin, has),
                (unread, None),
            ],
            &[],
            &[],
        );
        assert!(s.skills.is_empty());
        assert_eq!(s.dropped.len(), 1);
        assert_eq!(s.dropped[0].name, "acme/unread");
    }

    #[test]
    fn the_section_fits_its_room_and_frames_descriptions() {
        let p = project();
        let skills: Vec<Skill> = (0..40).map(|i| skill(&format!("s{i}"))).collect();
        let s = resolve(
            Some(&p),
            &[(source("acme/a", json!("all")), Some(Arc::new(skills)))],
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
}
