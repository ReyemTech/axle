//! Knowledge's rules: what `knowledge_post` accepts, how `knowledge_list` ranks, and how
//! `knowledge_get` pages one note or doc and rebuilds its older versions. A `doc` is a note
//! with a name (its one path), a body up to [`DOC_BODY_MAX`] bytes, no staleness, and a
//! title-only row in lists, which leave docs out unless asked for by kind or a query.
//!
//! The store folds and supersedes (`store::knowledge`); this module validates a post
//! (limits, the evidence a `patch_summary` needs, the task and the note it resolves) and
//! orders a read: a note on the asked paths (or the caller's live reservations) first, then
//! one of the asked task (or the caller's held tasks), then the query's relevance, then
//! pinned, then newest. Search is by keyword; with the query's vector (`ListInput::semantic`,
//! `service::embeddings`) it blends in cosine similarity over the candidates' vectors of the
//! same model: a note matches on its keywords or on [`MIN_SIMILARITY`], and its relevance is
//! its similarity plus [`KEYWORD_WEIGHT`] for a keyword match (a note without a vector
//! matches by keyword only). A note not pinned and untouched for [`STALE_AFTER_DAYS`] is
//! stale and left out, with closed ones, unless `include_closed`.
//!
//! `forget` archives a note with a reason. For [`FORGET_GUARD_DAYS`] after, an agent's post
//! that would bring it back (same kind, and the same fold key or the same title, case and
//! spacing aside) is refused; the owner may re-add it. A post or reason carrying the
//! server's frame markers is refused too: knowledge is the author's own words, never a
//! peer's framed text carried over.

use std::collections::HashSet;

use time::{Duration, OffsetDateTime};

use crate::domain::{AgentId, FindingId, ProjectId, SessionId, TaskId, TaskStatus};
use crate::store::{
    Finding, FindingAction, FindingEmbedding, FindingEvent, FindingEventKind, FindingFilter,
    FindingKind, FindingStatus, FindingStatusChange, NewProjectFinding, PostedFinding, Store,
    StoreError, TaskFilter, globs_overlap, normalise_path,
};

pub const TITLE_MAX: usize = 200;
pub const BODY_MAX: usize = 2000;
/// Longest `doc` body, in bytes (the limit task bodies and plans have).
pub const DOC_BODY_MAX: usize = 65_536;
/// Most of a body `knowledge_get` returns in one call, in bytes, cut at a line end.
pub const PAGE_BYTES: usize = 24 * 1024;
pub const EVIDENCE_MAX: usize = 500;
pub const PATHS_MAX: usize = 8;
pub const TAGS_MAX: usize = 8;
/// Longest path or symbol, in characters.
pub const NAME_MAX: usize = 300;
/// Longest tag, in characters.
pub const TAG_MAX: usize = 50;
/// A note not pinned whose text is older than this is stale.
pub const STALE_AFTER_DAYS: i64 = 90;
/// How long after a forget an agent's re-post of the note is refused.
pub const FORGET_GUARD_DAYS: i64 = 14;
/// Longest forget reason, in characters.
pub const REASON_MAX: usize = 500;
/// Notes listed when none is asked for, and the most allowed.
pub const LIST_LIMIT: u32 = 20;
pub const LIST_MAX: u32 = 100;
/// Candidates read per store query before ranking (newest and pinned first).
const CANDIDATES: u32 = 200;
/// What `knowledge_list` reports as its search mode without a query vector.
pub const SEARCH_MODE: &str = "keyword";
/// ... and with one.
pub const SEMANTIC_MODE: &str = "semantic";
/// The least cosine similarity that matches a note without its keywords.
pub const MIN_SIMILARITY: f32 = 0.3;
/// What a keyword match adds to a note's relevance in a semantic search.
pub const KEYWORD_WEIGHT: f32 = 0.2;

#[derive(Debug, thiserror::Error)]
pub enum KnowledgeError {
    /// Bad input the caller can fix.
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn invalid<T>(m: impl Into<String>) -> Result<T, KnowledgeError> {
    Err(KnowledgeError::Invalid(m.into()))
}

/// A note to post, as the caller sent it.
#[derive(Debug, Clone)]
pub struct PostInput {
    pub kind: FindingKind,
    pub title: String,
    pub body: Option<String>,
    pub evidence: Option<String>,
    pub paths: Vec<String>,
    pub symbol: Option<String>,
    pub task: Option<TaskId>,
    pub tags: Vec<String>,
    /// An open note in the project this post resolves.
    pub resolve: Option<FindingId>,
}

/// What a post did.
#[derive(Debug, Clone)]
pub struct Posted {
    pub posted: PostedFinding,
    /// The note `resolve` named, when it was open and is now resolved.
    pub resolved: Option<FindingId>,
}

/// Whether `evidence` names a commit sha, a PR (URL or `#n`) or a test (`test:<name>`).
pub fn has_evidence(evidence: &str) -> bool {
    evidence.split_whitespace().any(|w| {
        let w = w.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '.'));
        let sha = (7..=40).contains(&w.len()) && w.chars().all(|c| c.is_ascii_hexdigit());
        let pr_ref = w
            .strip_prefix('#')
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        let pr_url = (w.starts_with("https://") || w.starts_with("http://"))
            && w.split('/').collect::<Vec<_>>().windows(2).any(|p| {
                matches!(p[0], "pull" | "pulls" | "merge_requests")
                    && !p[1].is_empty()
                    && p[1].chars().all(|c| c.is_ascii_digit())
            });
        let test = w.strip_prefix("test:").is_some_and(|n| !n.is_empty());
        sha || pr_ref || pr_url || test
    })
}

/// A path, symbol or tag: one token (no whitespace or control characters), so it cannot
/// carry prose into a reader's context unframed.
fn token(what: &str, s: &str, max: usize) -> Result<(), KnowledgeError> {
    if s.is_empty() {
        return invalid(format!("{what} is empty"));
    }
    if s.chars().count() > max {
        return invalid(format!("{what} {s:?} is longer than {max} characters"));
    }
    // Zero-width and bidi characters too: `defuse` reads them as spaces between frame words.
    if s.chars()
        .any(|c| c.is_whitespace() || c.is_control() || crate::mcp::invisible(c))
    {
        return invalid(format!("{what} {s:?} must be one word, without spaces"));
    }
    Ok(())
}

fn limit(what: &str, s: &str, max: usize) -> Result<(), KnowledgeError> {
    if s.chars().count() > max {
        return invalid(format!("{what} is longer than {max} characters"));
    }
    Ok(())
}

/// Refuses `text` when it carries a frame marker (`[axl from …`, the frame's tail, the
/// owner's frame head): text copied from a tool result, a peer's words rather than the
/// caller's.
fn own_words(what: &str, text: &str) -> Result<(), KnowledgeError> {
    if crate::shared::protocol::defuse(text) != text {
        return invalid(format!(
            "{what} carries Axle's frame markers, so it quotes another party's framed text; \
             knowledge never stores instructions taken from peers. Write the fact in your own \
             words, without the frame"
        ));
    }
    Ok(())
}

/// A title as the re-add guard compares it: lower-cased, spacing collapsed.
fn same_title(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// The note forgotten in `project` within [`FORGET_GUARD_DAYS`] that a post of `kind` with
/// `title` and `fold` would bring back, with when it was forgotten.
async fn forgotten_match(
    store: &dyn Store,
    project: ProjectId,
    kind: FindingKind,
    title: &str,
    fold: Option<&str>,
    now: OffsetDateTime,
) -> Result<Option<(FindingId, OffsetDateTime)>, KnowledgeError> {
    let base = FindingFilter {
        project,
        kind: Some(kind),
        status: Some(FindingStatus::Archived),
        include_closed: true,
        task: None,
        tags: &[],
        paths: &[],
        query: None,
        no_docs: false,
        fold_key: None,
        // No cap: a guarded match older than a capped read's newest would slip through. The
        // rows are this kind's archived notes holding every title word, or of the one key.
        limit: u32::MAX,
    };
    let mut candidates = store
        .list_findings(&FindingFilter {
            query: Some(title),
            ..base.clone()
        })
        .await?;
    if let Some(key) = fold {
        candidates.extend(
            store
                .list_findings(&FindingFilter {
                    fold_key: Some(key),
                    ..base
                })
                .await?,
        );
    }
    let since = now - Duration::days(FORGET_GUARD_DAYS);
    for c in candidates {
        let key_match = fold.is_some() && c.fold_key.as_deref() == fold;
        if !key_match && !same_title(&c.title, title) {
            continue;
        }
        let Some((_, events)) = store.get_finding(c.id).await? else {
            continue;
        };
        let forgot = events
            .iter()
            .rev()
            .find(|e| crate::store::forgotten_reason(e).is_some());
        if let Some(e) = forgot.filter(|e| e.at > since) {
            return Ok(Some((c.id, e.at)));
        }
    }
    Ok(None)
}

/// Forgets the note `id` of `project` (`agent` `None`: the owner): archives it with
/// `reason`, so lists and recall leave it out and an agent's re-post of it is refused for
/// [`FORGET_GUARD_DAYS`]. `false`: it was already archived.
pub async fn forget(
    store: &dyn Store,
    project: ProjectId,
    agent: Option<AgentId>,
    id: FindingId,
    reason: &str,
    now: OffsetDateTime,
) -> Result<bool, KnowledgeError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return invalid("say why the note is forgotten: reason is empty");
    }
    limit("reason", reason, REASON_MAX)?;
    own_words("reason", reason)?;
    let project = live(store, project).await?;
    match store.get_finding(id).await? {
        Some((f, _)) if live(store, f.project).await? == project => {}
        _ => return invalid(format!("no note or doc {id} in this project")),
    }
    Ok(store
        .set_finding_status(&FindingStatusChange {
            id,
            action: FindingAction::Forget,
            reason: Some(reason),
            agent,
            now,
        })
        .await?)
}

/// The project `id` now is: itself, or the project it was moved or merged into, as the
/// store reads the board (a note keeps the `project_id` it was posted under).
async fn live(store: &dyn Store, id: ProjectId) -> Result<ProjectId, StoreError> {
    Ok(store.get_project(id).await?.map_or(id, |p| p.id))
}

/// Validates and posts a note in `project` (`author` `None`: the owner, through the UI), then
/// resolves the note `resolve` names.
pub async fn post(
    store: &dyn Store,
    project: ProjectId,
    author: Option<AgentId>,
    p: PostInput,
    now: OffsetDateTime,
) -> Result<Posted, KnowledgeError> {
    let title = p.title.trim();
    if title.is_empty() {
        return invalid("title is empty");
    }
    limit("title", title, TITLE_MAX)?;
    let doc = p.kind == FindingKind::Doc;
    let body = p.body.as_deref().map(str::trim).unwrap_or_default();
    if doc {
        if body.len() > DOC_BODY_MAX {
            return invalid(format!(
                "a doc's body is at most {DOC_BODY_MAX} bytes; split it into several docs"
            ));
        }
        if p.paths.len() != 1 {
            return invalid("a doc needs exactly one path: its name, such as .planning/ROADMAP.md");
        }
        if p.symbol.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return invalid("a doc takes no symbol: its path is its name");
        }
    } else {
        limit("body", body, BODY_MAX)?;
    }
    let evidence = p
        .evidence
        .as_deref()
        .map(str::trim)
        .filter(|e| !doc && !e.is_empty());
    if let Some(e) = evidence {
        limit("evidence", e, EVIDENCE_MAX)?;
    }
    if p.kind == FindingKind::PatchSummary && !evidence.is_some_and(has_evidence) {
        return invalid(
            "a patch_summary needs evidence: a commit sha, a PR URL or #n, or test:<name> \
             (not empty or \"tbd\")",
        );
    }
    if p.paths.len() > PATHS_MAX {
        return invalid(format!("at most {PATHS_MAX} paths"));
    }
    let paths: Vec<String> = p.paths.iter().map(|s| normalise_path(s)).collect();
    for path in &paths {
        token("path", path, NAME_MAX)?;
    }
    let symbol = p.symbol.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(s) = symbol {
        token("symbol", s, NAME_MAX)?;
    }
    if p.tags.len() > TAGS_MAX {
        return invalid(format!("at most {TAGS_MAX} tags"));
    }
    let mut tags: Vec<String> = Vec::with_capacity(p.tags.len());
    for t in &p.tags {
        let t = t.trim().to_lowercase();
        token("tag", &t, TAG_MAX)?;
        if !tags.contains(&t) {
            tags.push(t);
        }
    }
    own_words("title", title)?;
    own_words("body", body)?;
    if let Some(e) = evidence {
        own_words("evidence", e)?;
    }
    let project = live(store, project).await?;
    // The owner may re-add a forgotten note; an agent waits out the guard.
    if author.is_some() {
        let fold = crate::store::fold_key(p.kind, &paths, symbol);
        if let Some((id, at)) =
            forgotten_match(store, project, p.kind, title, fold.as_deref(), now).await?
        {
            let until = (at + Duration::days(FORGET_GUARD_DAYS)).date();
            return invalid(format!(
                "this matches note {id}, forgotten on {}; it cannot be posted again before \
                 {until} unless the owner re-adds it in the UI",
                at.date(),
            ));
        }
    }
    if let Some(task) = p.task {
        let in_project = match store.get_task(task).await? {
            None => false,
            Some(t) if live(store, t.project_id).await? == project => true,
            Some(_) => {
                let mut found = false;
                for p in store.task_projects(task).await? {
                    found |= live(store, p).await? == project;
                }
                found
            }
        };
        if !in_project {
            return invalid(format!("task {task} is not a task of this project"));
        }
    }
    if let Some(id) = p.resolve {
        match store.get_finding(id).await? {
            Some((f, _))
                if f.status == FindingStatus::Open && live(store, f.project).await? == project => {}
            _ => return invalid(format!("finding {id} is not an open note of this project")),
        }
    }
    let posted = store
        .post_finding(&NewProjectFinding {
            id: FindingId::new(),
            project,
            kind: p.kind,
            title,
            body,
            evidence,
            paths: &paths,
            symbol,
            task: p.task,
            tags: &tags,
            author,
            now,
        })
        .await?;
    let resolved = match p.resolve {
        // A post that folded into the note it names leaves it open.
        Some(id) if id != posted.finding.id => store
            .set_finding_status(&FindingStatusChange {
                id,
                action: FindingAction::Resolve,
                reason: None,
                agent: author,
                now,
            })
            .await?
            .then_some(id),
        _ => None,
    };
    Ok(Posted { posted, resolved })
}

/// What a read asks for; `paths` and `tasks` rank, the rest filter.
#[derive(Debug, Clone, Default)]
pub struct ListInput {
    /// Globs or paths, each optionally `path#symbol`; empty: the caller's reservations.
    pub paths: Vec<String>,
    /// Empty: the caller's held tasks.
    pub tasks: Vec<TaskId>,
    pub kind: Option<FindingKind>,
    pub tag: Option<String>,
    pub include_closed: bool,
    pub query: Option<String>,
    pub limit: Option<u32>,
    /// The query's vector: blends similarity into the ranking (`None`: keyword only).
    pub semantic: Option<FindingEmbedding>,
}

/// One listed note and why it ranks where it does.
#[derive(Debug, Clone)]
pub struct Ranked {
    pub finding: Finding,
    pub path_match: bool,
    pub task_match: bool,
    pub stale: bool,
    /// A semantic search matched it by meaning (not only by its keywords).
    pub semantic_match: bool,
    /// Its similarity, plus the keyword weight; 0 outside a semantic search.
    pub relevance: f32,
}

/// The paths of the live reservations `session` holds in `project`, and their tasks: what a
/// read with no paths or task ranks by.
pub async fn caller_context(
    store: &dyn Store,
    project: ProjectId,
    session: SessionId,
    now: OffsetDateTime,
) -> Result<(Vec<String>, Vec<TaskId>), StoreError> {
    let (paths, mut tasks) = reserved(store, project, session, now).await?;
    // Held tasks that declared no paths still rank their notes.
    for status in [
        TaskStatus::Planning,
        TaskStatus::Claimed,
        TaskStatus::Blocked,
        TaskStatus::Review,
    ] {
        let held = store
            .list_tasks(&TaskFilter {
                project: Some(project),
                status: Some(status),
                ..TaskFilter::default()
            })
            .await?;
        for t in held {
            let live = t.lease_expires_at.is_some_and(|e| e > now);
            if t.owner_session_id == Some(session) && live && !tasks.contains(&t.id) {
                tasks.push(t.id);
            }
        }
    }
    Ok((paths, tasks))
}

/// The paths of the live reservations `session` holds in `project`, and their tasks.
async fn reserved(
    store: &dyn Store,
    project: ProjectId,
    session: SessionId,
    now: OffsetDateTime,
) -> Result<(Vec<String>, Vec<TaskId>), StoreError> {
    let mut paths = Vec::new();
    let mut tasks = Vec::new();
    for r in store.live_reservations(Some(project), now).await? {
        if r.task.owner_session_id != Some(session) {
            continue;
        }
        if !tasks.contains(&r.task.id) {
            tasks.push(r.task.id);
        }
        for p in r.paths {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    Ok((paths, tasks))
}

/// Whether the note is on one of `asked` (`glob` or `glob#symbol`): a path that overlaps
/// the glob or lies under it as a directory, with the same symbol when one is asked.
fn on_paths(f: &Finding, asked: &[(String, Option<String>)]) -> bool {
    asked.iter().any(|(glob, symbol)| {
        let symbol_ok = symbol.is_none() || symbol.as_deref() == f.symbol.as_deref();
        let under = |a: &str, b: &str| {
            a == b
                || b.strip_prefix(a)
                    .is_some_and(|r| a.ends_with('/') || r.starts_with('/'))
        };
        symbol_ok
            && f.paths
                .iter()
                .any(|p| under(glob, p) || under(p, glob) || globs_overlap(glob, p))
    })
}

/// The longest leading part of a glob without a wildcard: what the store's prefix filter
/// takes.
fn literal_prefix(glob: &str) -> &str {
    let end = glob.find(['*', '?', '[', '{']).unwrap_or(glob.len());
    &glob[..end]
}

/// Notes in `project` matching the filters, ranked (see the module doc). `context`: the
/// caller's reservations and held tasks, used when the input names no paths or task.
pub async fn list(
    store: &dyn Store,
    project: ProjectId,
    input: &ListInput,
    context: (Vec<String>, Vec<TaskId>),
    now: OffsetDateTime,
) -> Result<Vec<Ranked>, KnowledgeError> {
    if !input.paths.is_empty() && input.paths.len() > 50 {
        return invalid("at most 50 paths");
    }
    // The limit applies to paths the caller supplied. Implicit context can include more
    // than 50 paths when a session holds several tasks, so rank by the first 50.
    let paths = if input.paths.is_empty() {
        context.0.into_iter().take(50).collect()
    } else {
        input.paths.clone()
    };
    let tasks = if input.tasks.is_empty() {
        context.1
    } else {
        input.tasks.clone()
    };
    let asked: Vec<(String, Option<String>)> = paths
        .iter()
        .map(|p| match p.split_once('#') {
            Some((p, s)) => (normalise_path(p), Some(s.trim().to_string())),
            None => (normalise_path(p), None),
        })
        .filter(|(p, _)| !p.is_empty())
        .collect();
    let tags: Vec<String> = input
        .tag
        .as_deref()
        .map(|t| vec![t.trim().to_lowercase()])
        .unwrap_or_default();
    let query = input
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty());
    let semantic = input.semantic.as_ref().filter(|_| query.is_some());
    let base = FindingFilter {
        project,
        kind: input.kind,
        status: None,
        include_closed: input.include_closed,
        task: None,
        tags: &tags,
        paths: &[],
        query,
        // Docs are pull-only: listed when asked for by kind, or as a query's matches.
        no_docs: query.is_none(),
        fold_key: None,
        limit: CANDIDATES,
    };
    // The newest, and separately the ones under the asked paths and of the asked tasks, so
    // an older note on them is not crowded out of the candidates. shortcut: past 200 of
    // any read, the oldest are not ranked; page in the store if projects outgrow that.
    let prefixes: Vec<String> = asked
        .iter()
        .map(|(p, _)| literal_prefix(p).to_string())
        .collect();
    let mut reads = vec![base.clone()];
    if !prefixes.is_empty() {
        reads.push(FindingFilter {
            paths: &prefixes,
            ..base.clone()
        });
    }
    // shortcut: the first 10 tasks only; a session rarely holds more.
    for task in tasks.iter().take(10) {
        reads.push(FindingFilter {
            task: Some(*task),
            ..base.clone()
        });
    }
    // A semantic search runs each read twice: without the keyword filter for matches by
    // meaning (filtered below), and with it, so newer notes that do not match never crowd
    // a keyword match out of a read that keyword search alone would have found it in.
    let queries: &[Option<&str>] = if semantic.is_some() {
        &[None, query]
    } else {
        &[query]
    };
    let mut found = Vec::new();
    // A listed doc has no body to match in Rust: the keyword read's rows matched in the store.
    let mut keyword_ids = HashSet::new();
    for read in &reads {
        for q in queries {
            let rows = store
                .list_findings(&FindingFilter {
                    query: *q,
                    ..read.clone()
                })
                .await?;
            if q.is_some() {
                keyword_ids.extend(rows.iter().map(|f| f.id));
            }
            found.extend(rows);
        }
    }
    let stale_before = now - Duration::days(STALE_AFTER_DAYS);
    let mut seen = HashSet::new();
    let terms = crate::store::query_terms(query);
    let mut ranked: Vec<Ranked> = found
        .into_iter()
        .filter(|f| seen.insert(f.id))
        .filter_map(|f| {
            let (mut semantic_match, mut relevance) = (false, 0.0);
            if let Some(q) = semantic {
                let text = crate::store::search_text(&f.title, &f.body);
                let keyword =
                    keyword_ids.contains(&f.id) || terms.iter().all(|t| text.contains(t.as_str()));
                let similarity = f
                    .embedding
                    .as_ref()
                    .filter(|e| e.model == q.model)
                    .and_then(|e| crate::service::embeddings::cosine(&e.vector, &q.vector))
                    .unwrap_or(0.0);
                semantic_match = similarity >= MIN_SIMILARITY;
                if !keyword && !semantic_match {
                    return None;
                }
                relevance = similarity.max(0.0) + if keyword { KEYWORD_WEIGHT } else { 0.0 };
            }
            Some(Ranked {
                path_match: on_paths(&f, &asked),
                task_match: f.task.is_some_and(|t| tasks.contains(&t)),
                // A roadmap nobody touched is still the roadmap.
                stale: !f.pinned && f.kind != FindingKind::Doc && f.updated_at < stale_before,
                semantic_match,
                relevance,
                finding: f,
            })
        })
        .filter(|r| input.include_closed || !r.stale)
        .collect();
    ranked.sort_by(|a, b| {
        (b.path_match, b.task_match)
            .cmp(&(a.path_match, a.task_match))
            .then(b.relevance.total_cmp(&a.relevance))
            .then(
                (b.finding.pinned, b.finding.updated_at, b.finding.id).cmp(&(
                    a.finding.pinned,
                    a.finding.updated_at,
                    a.finding.id,
                )),
            )
    });
    ranked.truncate(input.limit.unwrap_or(LIST_LIMIT).clamp(1, LIST_MAX) as usize);
    Ok(ranked)
}

pub use crate::shared::text::SUMMARY_TOP;

/// What SessionStart and `whoami` say about the board: how many open notes match the
/// session's reservations or held tasks, how many are open, and the top ones, ranked as
/// `knowledge_list` with no arguments ranks them.
#[derive(Debug, Clone)]
pub struct Summary {
    pub matching: usize,
    pub open: usize,
    pub top: Vec<Finding>,
}

/// The board's summary for `session` in `project`. `held`: the live tasks the session holds
/// in `project`, when the caller already read them (`whoami`); else they are read here.
pub async fn summary(
    store: &dyn Store,
    project: ProjectId,
    session: SessionId,
    held: Option<Vec<TaskId>>,
    now: OffsetDateTime,
) -> Result<Summary, KnowledgeError> {
    let (mut paths, tasks) = match held {
        None => caller_context(store, project, session, now).await?,
        Some(held) => {
            let (paths, mut tasks) = reserved(store, project, session, now).await?;
            for t in held {
                if !tasks.contains(&t) {
                    tasks.push(t);
                }
            }
            (paths, tasks)
        }
    };
    // `list` refuses more than 50 paths; a summary ranks by the first 50.
    paths.truncate(50);
    let context = (paths, tasks);
    // shortcut: both counts stop at LIST_MAX notes; count in the store if boards outgrow it.
    let input = ListInput {
        limit: Some(LIST_MAX),
        ..ListInput::default()
    };
    let ranked = list(store, project, &input, context, now).await?;
    Ok(Summary {
        matching: ranked
            .iter()
            .filter(|r| r.path_match || r.task_match)
            .count(),
        open: ranked.len(),
        top: ranked
            .into_iter()
            .take(SUMMARY_TOP)
            .map(|r| r.finding)
            .collect(),
    })
}

/// One page of a body, cut at line ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub text: String,
    /// The first and last line returned, from 1 (`to < from` for an empty body).
    pub lines: (usize, usize),
    pub total_lines: usize,
    /// The line the next page starts at; `None` at the end.
    pub next_line: Option<usize>,
}

/// The lines of `body` from `from_line` (1-based) that fit in `max` bytes, cut at a line
/// end; always at least one line, so a line longer than `max` comes whole (a body is at most
/// [`DOC_BODY_MAX`]).
pub fn page(body: &str, from_line: usize, max: usize) -> Page {
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let total_lines = lines.len();
    let from = from_line.max(1);
    let mut text = String::new();
    let mut to = from - 1;
    for line in lines.iter().skip(from - 1) {
        if to >= from && text.len() + line.len() > max {
            break;
        }
        text.push_str(line);
        to += 1;
    }
    Page {
        text,
        lines: (from, to),
        total_lines,
        next_line: (to < total_lines).then_some(to + 1),
    }
}

/// One version of a note or doc: 1 for the first post, plus one per fold.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub n: i64,
    pub title: String,
    pub body: String,
    pub at: OffsetDateTime,
    /// `None`: the owner.
    pub author: Option<AgentId>,
}

/// Every version of `f`, oldest first, rebuilt from its history: each fold's `previous`
/// holds the text it replaced, the current row the last.
pub fn versions(f: &Finding, events: &[FindingEvent]) -> Vec<Version> {
    let writes: Vec<&FindingEvent> = events
        .iter()
        .filter(|e| matches!(e.event, FindingEventKind::Posted | FindingEventKind::Folded))
        .collect();
    let mut out: Vec<Version> = Vec::with_capacity(writes.len());
    for (i, e) in writes.iter().enumerate() {
        let text = match writes.get(i + 1) {
            Some(next) => {
                let prev = next.previous.as_ref();
                let field = |k: &str| {
                    prev.and_then(|p| p.get(k))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                (field("title"), field("body"))
            }
            None => (f.title.clone(), f.body.clone()),
        };
        out.push(Version {
            n: i as i64 + 1,
            title: text.0,
            body: text.1,
            at: e.at,
            author: e.agent,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_needs_a_sha_pr_or_test() {
        for ok in [
            "abc1234",
            "fixed in #42",
            "https://github.com/acme/web/pull/7",
            "test:store_knowledge::fold",
            "commits 0123456789abcdef0123456789abcdef01234567.",
        ] {
            assert!(has_evidence(ok), "{ok}");
        }
        for bad in [
            "",
            "tbd",
            "TBD",
            "#",
            "test:",
            "abc12",
            "https://x/pull/",
            "it works",
        ] {
            assert!(!has_evidence(bad), "{bad}");
        }
    }

    #[test]
    fn pages_cut_at_line_ends_and_keep_a_long_line_whole() {
        let p = page("a\nbb\nccc\n", 1, 5);
        assert_eq!(
            (p.text.as_str(), p.lines, p.next_line),
            ("a\nbb\n", (1, 2), Some(3))
        );
        let p = page("a\nbb\nccc\n", 3, 1);
        assert_eq!(
            (p.text.as_str(), p.lines, p.next_line),
            ("ccc\n", (3, 3), None)
        );
        assert_eq!(page("a\nbb\nccc\n", 1, 100).total_lines, 3);
        let p = page("", 1, 10);
        assert_eq!((p.lines, p.total_lines, p.next_line), ((1, 0), 0, None));
        let p = page("a\n", 9, 10);
        assert_eq!((p.text.as_str(), p.next_line), ("", None));
    }

    #[test]
    fn glob_prefix_stops_at_the_first_wildcard() {
        assert_eq!(literal_prefix("src/store/**"), "src/store/");
        assert_eq!(literal_prefix("src/a.rs"), "src/a.rs");
    }
}
