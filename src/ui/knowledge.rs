//! Knowledge in the UI: the project page's Knowledge section, with **Findings** (each note's
//! kind, title, paths, evidence, author, age and status in words, filters by kind and status,
//! a row expanding to its body and history; the owner's Pin, Unpin, Resolve, Archive and
//! Forget) and **Docs** (one row per open doc, by name, with Archive and Forget), the doc page (a doc's Markdown
//! rendered, any version), and the task page's short list of the notes linked to the task.
//! Titles, bodies, paths and evidence are agent-written: the templates frame them as peer
//! text, askama escapes them, and Markdown goes through the sanitising renderer.
//!
//! No live refresh: a post or curation step publishes no event yet, so the section shows
//! what was there when the page loaded.

use askama::Template;
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::task_page::Stamp;
use super::views::{Labels, UiError, UiResult, html};
use crate::domain::{FindingId, ProjectId, TaskId};
use crate::http::AppState;
use crate::store::{
    Finding, FindingAction, FindingEventKind, FindingFilter, FindingKind, FindingStatus,
    FindingStatusChange, Store, StoreResult,
};

/// Notes the project page lists.
const PANEL_LIMIT: u32 = 50;
/// Notes the task page lists.
const TASK_LIMIT: u32 = 10;

const KINDS: [FindingKind; 4] = [
    FindingKind::Fact,
    FindingKind::Failed,
    FindingKind::PatchSummary,
    FindingKind::Suggestion,
];
const STATUSES: [FindingStatus; 4] = [
    FindingStatus::Open,
    FindingStatus::Superseded,
    FindingStatus::Resolved,
    FindingStatus::Archived,
];

/// A kind in words.
pub fn kind_label(k: FindingKind) -> &'static str {
    match k {
        FindingKind::Fact => "fact",
        FindingKind::Failed => "failed approach",
        FindingKind::PatchSummary => "patch summary",
        FindingKind::Suggestion => "suggestion",
        FindingKind::Doc => "doc",
    }
}

/// The project page's filters (`?kind=&status=&closed=on`); unknown values mean no filter.
#[derive(Deserialize, Default, Clone)]
pub struct FindingsQuery {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub closed: Option<String>,
}

impl FindingsQuery {
    fn kind(&self) -> Option<FindingKind> {
        self.kind
            .as_deref()
            .and_then(|k| FindingKind::parse(k).ok())
            // Docs have their own section.
            .filter(|k| *k != FindingKind::Doc)
    }

    fn status(&self) -> Option<FindingStatus> {
        self.status
            .as_deref()
            .and_then(|s| FindingStatus::parse(s).ok())
    }

    fn closed(&self) -> bool {
        self.closed.as_deref() == Some("on")
    }

    /// The filters as a query string (`?…`, empty when none is set), for the way back.
    fn query(&self) -> String {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        if let Some(k) = self.kind() {
            pairs.push(("kind", k.as_str()));
        }
        if let Some(s) = self.status() {
            pairs.push(("status", s.as_str()));
        }
        if self.closed() {
            pairs.push(("closed", "on"));
        }
        if pairs.is_empty() {
            return String::new();
        }
        format!(
            "?{}",
            serde_urlencoded::to_string(&pairs).unwrap_or_default()
        )
    }
}

/// One word of a note's evidence; a commit sha, a PR (URL or `#n`) or another web link links.
pub struct EvidencePart {
    pub text: String,
    pub href: Option<String>,
}

/// Splits evidence into words, linking each that names a commit, a PR or a web page; a sha
/// or `#n` links only when the project has a repository URL.
pub fn evidence_parts(evidence: &str, repo: Option<&str>) -> Vec<EvidencePart> {
    evidence
        .split_whitespace()
        .map(|w| {
            let core = w.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '.'));
            let href = if core.starts_with("https://") || core.starts_with("http://") {
                Some(core.to_string())
            } else if (7..=40).contains(&core.len()) && core.chars().all(|c| c.is_ascii_hexdigit())
            {
                repo.map(|r| format!("{r}/commit/{core}"))
            } else if let Some(n) = core
                .strip_prefix('#')
                .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            {
                repo.map(|r| format!("{r}/pull/{n}"))
            } else {
                None
            };
            EvidencePart {
                text: w.to_string(),
                href,
            }
        })
        .collect()
}

/// One history entry, in words.
pub struct HistoryRow {
    pub event: &'static str,
    pub by: String,
    pub at: Stamp,
    /// A fold's replaced title, agent-written.
    pub replaced: Option<String>,
    /// A forget's reason, agent-written.
    pub reason: Option<String>,
}

/// One note on the project page.
pub struct FindingRow {
    pub id: String,
    pub kind: &'static str,
    pub kind_label: &'static str,
    pub title: String,
    pub body: String,
    pub paths: Vec<String>,
    pub symbol: Option<String>,
    pub evidence: Vec<EvidencePart>,
    pub task: Option<String>,
    pub author: String,
    pub age: Stamp,
    pub status: &'static str,
    pub pinned: bool,
    pub can_resolve: bool,
    pub can_archive: bool,
    pub history: Vec<HistoryRow>,
}

/// The project page's Findings section.
pub struct FindingsPanel {
    pub rows: Vec<FindingRow>,
    /// The filters as set (`""`: any).
    pub kind: &'static str,
    pub status: &'static str,
    pub closed: bool,
    /// `(value, words)` for the filter selects.
    pub kinds: Vec<(&'static str, &'static str)>,
    pub statuses: Vec<&'static str>,
    /// The list was cut at its limit.
    pub more: bool,
}

async fn author(labels: &mut Labels<'_>, f: &Finding) -> StoreResult<String> {
    who(labels, f.author).await
}

/// An author in words: the agent's label, or "you" for the owner.
async fn who(labels: &mut Labels<'_>, a: Option<crate::domain::AgentId>) -> StoreResult<String> {
    match a {
        Some(a) => labels.agent_label(a).await,
        None => Ok("you".into()),
    }
}

/// The Findings section of `project`'s page; `repo` links evidence.
pub async fn panel(
    store: &dyn Store,
    project: ProjectId,
    repo: Option<&str>,
    q: &FindingsQuery,
    now: OffsetDateTime,
) -> StoreResult<FindingsPanel> {
    let (kind, status) = (q.kind(), q.status());
    let mut found = store
        .list_findings(&FindingFilter {
            project,
            kind,
            status,
            include_closed: q.closed(),
            task: None,
            tags: &[],
            paths: &[],
            query: None,
            no_docs: true,
            fold_key: None,
            limit: PANEL_LIMIT + 1,
        })
        .await?;
    let more = found.len() > PANEL_LIMIT as usize;
    found.truncate(PANEL_LIMIT as usize);
    let mut labels = Labels::load(store).await?;
    let mut rows = Vec::with_capacity(found.len());
    for f in found {
        // shortcut: one history read per listed note (at most 50); batch it in the store if
        // the section gets slow.
        let events = store
            .get_finding(f.id)
            .await?
            .map(|(_, e)| e)
            .unwrap_or_default();
        let mut history = Vec::with_capacity(events.len());
        for e in events {
            let reason = crate::store::forgotten_reason(&e).map(str::to_string);
            history.push(HistoryRow {
                event: if reason.is_some() {
                    "forgotten"
                } else {
                    e.event.as_str()
                },
                by: match e.agent {
                    Some(a) => labels.agent_label(a).await?,
                    None => "you".into(),
                },
                at: Stamp::new(now, e.at),
                replaced: (e.event == FindingEventKind::Folded)
                    .then(|| {
                        e.previous
                            .as_ref()?
                            .get("title")?
                            .as_str()
                            .map(str::to_string)
                    })
                    .flatten(),
                reason,
            });
        }
        rows.push(FindingRow {
            id: f.id.to_string(),
            kind: f.kind.as_str(),
            kind_label: kind_label(f.kind),
            author: author(&mut labels, &f).await?,
            title: f.title,
            body: f.body,
            paths: f.paths,
            symbol: f.symbol,
            evidence: f
                .evidence
                .as_deref()
                .map(|e| evidence_parts(e, repo))
                .unwrap_or_default(),
            task: f.task.map(|t| t.to_string()),
            age: Stamp::new(now, f.created_at),
            status: f.status.as_str(),
            pinned: f.pinned,
            can_resolve: f.status == FindingStatus::Open,
            can_archive: f.status != FindingStatus::Archived,
            history,
        });
    }
    Ok(FindingsPanel {
        rows,
        kind: kind.map_or("", FindingKind::as_str),
        status: status.map_or("", FindingStatus::as_str),
        closed: q.closed(),
        kinds: KINDS.iter().map(|k| (k.as_str(), kind_label(*k))).collect(),
        statuses: STATUSES.iter().map(|s| s.as_str()).collect(),
        more,
    })
}

/// Docs the project page lists.
const DOCS_LIMIT: u32 = 200;

/// One open doc on the project page.
pub struct DocRow {
    pub id: String,
    pub name: String,
    pub title: String,
    pub version: i64,
    pub size: String,
    pub author: String,
    pub age: Stamp,
    pub pinned: bool,
}

/// A size in words: bytes under 1 KB, else KB with one decimal.
pub fn size_text(bytes: i64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// The Docs section of `project`'s page: its open docs, pinned first, then by name; one list
/// read, no bodies.
pub async fn docs(
    store: &dyn Store,
    project: ProjectId,
    now: OffsetDateTime,
) -> StoreResult<Vec<DocRow>> {
    let mut found = store
        .list_findings(&FindingFilter {
            project,
            kind: Some(FindingKind::Doc),
            status: None,
            include_closed: false,
            task: None,
            tags: &[],
            paths: &[],
            query: None,
            no_docs: false,
            fold_key: None,
            limit: DOCS_LIMIT,
        })
        .await?;
    found.sort_by(|a, b| (b.pinned, &a.paths).cmp(&(a.pinned, &b.paths)));
    let mut labels = Labels::load(store).await?;
    let mut rows = Vec::with_capacity(found.len());
    for f in found {
        rows.push(DocRow {
            id: f.id.to_string(),
            author: author(&mut labels, &f).await?,
            name: f.paths.first().cloned().unwrap_or_default(),
            title: f.title,
            version: f.version,
            size: size_text(f.bytes),
            age: Stamp::new(now, f.updated_at),
            pinned: f.pinned,
        });
    }
    Ok(rows)
}

/// One version in the doc page's Versions list.
pub struct VersionRow {
    pub n: i64,
    pub by: String,
    pub at: Stamp,
    pub size: String,
}

#[derive(Template)]
#[template(path = "doc.html")]
struct DocPage {
    shell: Shell,
    project_id: String,
    project_name: String,
    id: String,
    name: String,
    title: String,
    body: String,
    author: String,
    at: Stamp,
    /// The version shown, and the current one.
    version: i64,
    current: i64,
    status: &'static str,
    versions: Vec<VersionRow>,
}

impl DocPage {
    /// The body as safe HTML from its Markdown (raw HTML shows as text).
    fn body_html(&self) -> String {
        super::markdown::render(&self.body, Some(&format!("doc-{}", self.id)))
    }
}

#[derive(Deserialize, Default)]
pub struct DocQuery {
    #[serde(default)]
    version: Option<i64>,
}

/// `GET /ui/projects/{id}/docs/{finding}` (`?version=n`): one doc of this project, its
/// Markdown rendered, read-only, with its versions.
pub async fn doc_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path((id, finding)): Path<(String, String)>,
    Query(q): Query<DocQuery>,
) -> UiResult<Response> {
    let project = super::projects::project_of(&state, &id).await?;
    let fid: FindingId = finding
        .parse()
        .map_err(|_| UiError::NotFound("No such doc."))?;
    let Some((f, events)) = state.store.get_finding(fid).await? else {
        return Err(UiError::NotFound("No such doc."));
    };
    let home = state.store.get_project(f.project).await?.map(|p| p.id);
    if f.kind != FindingKind::Doc || home != Some(project.id) {
        return Err(UiError::NotFound("No such doc."));
    }
    let versions = crate::service::knowledge::versions(&f, &events);
    let current = versions.len() as i64;
    let Some(shown) = versions
        .iter()
        .find(|v| v.n == q.version.unwrap_or(current))
    else {
        return Err(UiError::NotFound("No such version of this doc."));
    };
    let now = state.clock.now();
    let mut labels = Labels::load(&*state.store).await?;
    let mut rows = Vec::with_capacity(versions.len());
    for v in versions.iter().rev() {
        rows.push(VersionRow {
            n: v.n,
            by: who(&mut labels, v.author).await?,
            at: Stamp::new(now, v.at),
            size: size_text(v.body.len() as i64),
        });
    }
    let page = DocPage {
        shell: Shell::load(&state, &session, Nav::Projects).await?,
        project_id: project.id.to_string(),
        project_name: project.display_name.clone(),
        id: f.id.to_string(),
        name: f.paths.first().cloned().unwrap_or_default(),
        title: shown.title.clone(),
        body: shown.body.clone(),
        author: who(&mut labels, shown.author).await?,
        at: Stamp::new(now, shown.at),
        version: shown.n,
        current,
        status: f.status.as_str(),
        versions: rows,
    };
    html(&page)
}

/// One note on the task page.
pub struct TaskFindingRow {
    pub id: String,
    pub project: String,
    pub kind: &'static str,
    pub kind_label: &'static str,
    pub title: String,
    pub status: &'static str,
    pub pinned: bool,
}

/// The notes linked to `task` in its home project and every project it spans (a note may
/// name a task of any of them), every status, pinned then newest; each keeps its project for
/// its link.
pub async fn for_task(
    store: &dyn Store,
    home: ProjectId,
    task: TaskId,
) -> StoreResult<Vec<TaskFindingRow>> {
    let mut projects = vec![home];
    for p in store.task_projects(task).await? {
        // A folded project reads as its survivor, whose board already holds its notes.
        projects.push(store.get_project(p).await?.map_or(p, |p| p.id));
    }
    let mut found: Vec<(ProjectId, Finding)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for project in projects {
        if !seen.insert(project) {
            continue;
        }
        let notes = store
            .list_findings(&FindingFilter {
                project,
                kind: None,
                status: None,
                include_closed: true,
                task: Some(task),
                tags: &[],
                paths: &[],
                query: None,
                no_docs: true,
                fold_key: None,
                limit: TASK_LIMIT,
            })
            .await?;
        found.extend(notes.into_iter().map(|f| (project, f)));
    }
    found.sort_by(|(_, a), (_, b)| {
        (b.pinned, b.updated_at, b.id).cmp(&(a.pinned, a.updated_at, a.id))
    });
    found.truncate(TASK_LIMIT as usize);
    Ok(found
        .into_iter()
        .map(|(project, f)| TaskFindingRow {
            id: f.id.to_string(),
            project: project.to_string(),
            kind: f.kind.as_str(),
            kind_label: kind_label(f.kind),
            title: f.title,
            status: f.status.as_str(),
            pinned: f.pinned,
        })
        .collect())
}

#[derive(Deserialize)]
pub struct ActForm {
    /// `pin`, `unpin`, `resolve`, `archive` or `forget`.
    action: String,
    /// A forget's reason; empty: the owner's default.
    #[serde(default)]
    reason: String,
    #[serde(flatten)]
    filters: FindingsQuery,
}

/// `POST /ui/projects/{id}/findings/{finding}` (`csrf`, `action`, the filters): the owner
/// pins, unpins, resolves, archives or forgets a note of this project, then back to the
/// section with the same filters. A forget by the owner does not stop the owner re-adding
/// it; it stops agents for `knowledge::FORGET_GUARD_DAYS`. A step that no longer applies (already resolved) changes nothing.
pub async fn act(
    State(state): State<AppState>,
    Path((id, finding)): Path<(String, String)>,
    axum::Form(form): axum::Form<ActForm>,
) -> UiResult<Response> {
    let project = super::projects::project_of(&state, &id).await?;
    let fid: FindingId = finding
        .parse()
        .map_err(|_| UiError::NotFound("No such finding."))?;
    let action = match form.action.as_str() {
        "pin" => FindingAction::Pin,
        "unpin" => FindingAction::Unpin,
        "resolve" => FindingAction::Resolve,
        "archive" => FindingAction::Archive,
        "forget" => FindingAction::Forget,
        _ => return Err(UiError::BadRequest("Unknown finding action.")),
    };
    let Some((f, _)) = state.store.get_finding(fid).await? else {
        return Err(UiError::NotFound("No such finding."));
    };
    // A note posted under a project since folded into this one reads as this one's.
    let home = state.store.get_project(f.project).await?.map(|p| p.id);
    if home != Some(project.id) {
        return Err(UiError::NotFound("No such finding."));
    }
    if action == FindingAction::Forget {
        let reason = Some(form.reason.trim())
            .filter(|r| !r.is_empty())
            .unwrap_or("forgotten by the owner");
        crate::service::knowledge::forget(
            &*state.store,
            project.id,
            None,
            fid,
            reason,
            state.clock.now(),
        )
        .await
        .map_err(|e| match e {
            crate::service::knowledge::KnowledgeError::Invalid(m) => UiError::Invalid(m),
            crate::service::knowledge::KnowledgeError::Store(e) => e.into(),
        })?;
    } else {
        state
            .store
            .set_finding_status(&FindingStatusChange {
                id: fid,
                action,
                reason: None,
                agent: None,
                now: state.clock.now(),
            })
            .await?;
    }
    if f.kind == FindingKind::Doc {
        return Ok(Redirect::to(&format!("/ui/projects/{}#docs", project.id)).into_response());
    }
    Ok(Redirect::to(&format!(
        "/ui/projects/{}{}#finding-{fid}",
        project.id,
        form.filters.query()
    ))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_links_shas_prs_and_urls() {
        let parts = evidence_parts(
            "fixed in abc1234, #42 and https://x.test/pull/7; see notes",
            Some("https://github.com/acme/web"),
        );
        let hrefs: Vec<_> = parts.iter().map(|p| p.href.as_deref()).collect();
        assert_eq!(
            hrefs,
            [
                None,
                None,
                Some("https://github.com/acme/web/commit/abc1234"),
                Some("https://github.com/acme/web/pull/42"),
                None,
                Some("https://x.test/pull/7"),
                None,
                None,
            ]
        );
        assert!(evidence_parts("#42", None)[0].href.is_none());
    }
}
