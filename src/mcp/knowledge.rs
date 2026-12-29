//! `knowledge_post`, `knowledge_list`, `knowledge_get` and `knowledge_forget`: Knowledge's tools (rules in
//! `service::knowledge`). A note's title, body and evidence come back framed as their
//! author's words;
//! `/v1/knowledge` returns the same objects ([`finding_json`]).

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AxleMcp, Labels, Source, ToolError, Untrusted, timestamp};
use crate::domain::{FindingId, ProjectId, TaskId};
use crate::service::identity::Resolved;
use crate::service::knowledge::{
    self, KnowledgeError, ListInput, PostInput, Posted, Ranked, SEARCH_MODE, SEMANTIC_MODE,
};
use crate::store::{Finding, FindingKind};

/// What a note records.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingKindParam {
    Fact,
    Failed,
    PatchSummary,
    Suggestion,
    Doc,
}

impl From<FindingKindParam> for FindingKind {
    fn from(k: FindingKindParam) -> Self {
        match k {
            FindingKindParam::Fact => FindingKind::Fact,
            FindingKindParam::Failed => FindingKind::Failed,
            FindingKindParam::PatchSummary => FindingKind::PatchSummary,
            FindingKindParam::Suggestion => FindingKind::Suggestion,
            FindingKindParam::Doc => FindingKind::Doc,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindingPostParams {
    /// `fact` (how something works), `failed` (an approach that did not work),
    /// `patch_summary` (what a change did; needs `evidence`), `suggestion`, or `doc` (a long
    /// Markdown document named by its one path).
    pub kind: FindingKindParam,
    /// One line, at most 200 characters.
    pub title: String,
    /// At most 2000 characters; a doc's at most 64 KB of Markdown, opening with a short
    /// summary (search by meaning reads only its first 2000 characters).
    pub body: Option<String>,
    /// A commit sha, a PR URL or `#n`, or `test:<name>` (at most 500 characters). Required
    /// for `patch_summary`.
    pub evidence: Option<String>,
    /// Repo-relative files or directories the note is about (at most 8, no spaces). A doc
    /// has exactly one: its name, such as `.planning/ROADMAP.md`.
    pub paths: Option<Vec<String>>,
    /// The function, type or test the note is about (no spaces). With `paths`, a later note
    /// of the same kind on the same first path and symbol updates this one.
    pub symbol: Option<String>,
    /// A task of this project the note came from (UUID).
    pub task: Option<String>,
    /// At most 8, one word each.
    pub tags: Option<Vec<String>>,
    /// An open note of this project this post resolves (its id).
    pub resolve: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindingListParams {
    /// Files, directories or globs to rank first (`path#symbol` also matches the symbol).
    /// Default: the paths your live tasks declared.
    pub paths: Option<Vec<String>>,
    /// Rank this task's notes next (UUID). Default: the tasks your session holds.
    pub task: Option<String>,
    /// Only notes of this kind.
    pub kind: Option<FindingKindParam>,
    /// Only notes with this tag.
    pub tag: Option<String>,
    /// Also resolved, superseded and archived notes, and stale ones (untouched for 90
    /// days and not pinned). Default false.
    pub include_closed: Option<bool>,
    /// Keywords; every one must appear in the title or body (case-insensitive).
    pub query: Option<String>,
    /// Default 20, at most 100.
    pub limit: Option<u32>,
    /// Another project's knowledge (key or display name). Default: your home project.
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KnowledgeGetParams {
    /// A note's or doc's id.
    pub id: Option<String>,
    /// Or a doc's name, such as `.planning/ROADMAP.md`. Exactly one of `id` or `path`.
    pub path: Option<String>,
    /// Another project's (key or display name). Default: your home project.
    pub project: Option<String>,
    /// An older version (1 is the first post). Default: the current one.
    pub version: Option<i64>,
    /// The first line to return, from 1. Default 1.
    pub from_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KnowledgeForgetParams {
    /// The note's or doc's id, in your home project.
    pub id: String,
    /// Why it is forgotten (at most 500 characters), in your own words.
    pub reason: String,
}

type ToolResult = Result<Value, ToolError>;

impl From<KnowledgeError> for ToolError {
    fn from(e: KnowledgeError) -> Self {
        match e {
            KnowledgeError::Invalid(m) => ToolError::Invalid(m),
            KnowledgeError::Store(e) => e.into(),
        }
    }
}

fn parse<T: std::str::FromStr>(what: &str, s: &str) -> Result<T, ToolError> {
    s.trim()
        .parse()
        .map_err(|_| ToolError::invalid(format!("{what} id {s:?} is not a valid id")))
}

fn home(me: &Resolved) -> Result<ProjectId, ToolError> {
    me.project
        .as_ref()
        .map(|p| p.id)
        .ok_or_else(|| ToolError::invalid("knowledge belongs to a project; this session has none"))
}

/// The project a read names (key or display name), else the caller's home project.
async fn read_project(
    state: &crate::http::AppState,
    me: &Resolved,
    name: Option<&str>,
) -> Result<ProjectId, ToolError> {
    match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => Ok(super::tools::project_named(&*state.store, n).await?.id),
        None => home(me),
    }
}

impl PostInput {
    /// The tool's (and `/v1`'s) parameters as a post.
    pub fn from_params(p: FindingPostParams) -> Result<Self, ToolError> {
        Ok(Self {
            kind: p.kind.into(),
            title: p.title,
            body: p.body,
            evidence: p.evidence,
            paths: p.paths.unwrap_or_default(),
            symbol: p.symbol,
            task: p.task.as_deref().map(|t| parse("task", t)).transpose()?,
            tags: p.tags.unwrap_or_default(),
            resolve: p
                .resolve
                .as_deref()
                .map(|f| parse::<FindingId>("finding", f))
                .transpose()?,
        })
    }
}

impl ListInput {
    pub fn from_params(p: FindingListParams) -> Result<Self, ToolError> {
        Ok(Self {
            paths: p.paths.unwrap_or_default(),
            tasks: p
                .task
                .as_deref()
                .map(|t| parse::<TaskId>("task", t))
                .transpose()?
                .into_iter()
                .collect(),
            kind: p.kind.map(Into::into),
            tag: p.tag,
            include_closed: p.include_closed.unwrap_or(false),
            query: p.query,
            limit: p.limit,
            semantic: None,
        })
    }
}

/// Posts as `me` in its home project.
pub(crate) async fn post_as(
    state: &crate::http::AppState,
    me: &Resolved,
    p: FindingPostParams,
) -> ToolResult {
    let project = home(me)?;
    let input = PostInput::from_params(p)?;
    let Posted { posted, resolved } = knowledge::post(
        &*state.store,
        project,
        Some(me.agent.id),
        input,
        state.clock.now(),
    )
    .await?;
    let mut labels = Labels::new(&*state.store);
    Ok(json!({
        "finding": finding_json(&mut labels, &posted.finding, None).await?,
        "folded": posted.folded,
        "unchanged": posted.unchanged,
        "version": posted.finding.version,
        "superseded": posted.superseded,
        "resolved": resolved,
    }))
}

/// `knowledge_forget`: forgets a note of `me`'s home project. `forgotten` false: it was
/// already archived (or forgotten).
pub(crate) async fn forget_as(
    state: &crate::http::AppState,
    me: &Resolved,
    p: KnowledgeForgetParams,
) -> ToolResult {
    let project = home(me)?;
    let id: FindingId = parse("finding", &p.id)?;
    let forgotten = knowledge::forget(
        &*state.store,
        project,
        Some(me.agent.id),
        id,
        &p.reason,
        state.clock.now(),
    )
    .await?;
    Ok(json!({ "id": id, "forgotten": forgotten, "guard_days": knowledge::FORGET_GUARD_DAYS }))
}

/// Lists for `me`, ranked by its reservations and held tasks when the params name none.
pub(crate) async fn list_for(
    state: &crate::http::AppState,
    me: &Resolved,
    p: FindingListParams,
) -> ToolResult {
    let project = read_project(state, me, p.project.as_deref()).await?;
    let mut input = ListInput::from_params(p)?;
    let now = state.clock.now();
    if let Some(q) = input
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
    {
        input.semantic = crate::service::embeddings::query_embedding(
            &*state.store,
            state.config.secret_key.as_ref(),
            q,
            now,
        )
        .await;
    }
    // The caller's reservations and held tasks rank only its home project's notes.
    let context = if me.project.as_ref().is_some_and(|h| h.id == project) {
        knowledge::caller_context(&*state.store, project, me.session.id, now).await?
    } else {
        (vec![], vec![])
    };
    let ranked = knowledge::list(&*state.store, project, &input, context, now).await?;
    let mut labels = Labels::new(&*state.store);
    let mut out = Vec::with_capacity(ranked.len());
    for r in &ranked {
        out.push(finding_json(&mut labels, &r.finding, Some(r)).await?);
    }
    let mode = if input.semantic.is_some() {
        SEMANTIC_MODE
    } else {
        SEARCH_MODE
    };
    Ok(json!({ "search": mode, "findings": out }))
}

/// `text` of `f` framed as its author's words (the owner's as the human frame).
fn frame(f: &Finding, author: &str, project: &str, text: &str) -> String {
    frame_as(f.author, author, project, text)
}

/// `text` framed as written by `by` (`None`: the owner, the human frame).
fn frame_as(by: Option<crate::domain::AgentId>, author: &str, project: &str, text: &str) -> String {
    let source = match by {
        Some(_) => Source::peer(author, project),
        None => Source::Owner,
    };
    Untrusted::new(source, text).frame()
}

/// Longest title, in characters, a summary shows (before its frame).
const SUMMARY_TITLE_CHARS: usize = 80;

/// The board's summary for `me` (`whoami`'s `findings`, `/v1/knowledge/summary`): `null`
/// without a home project, else `matching`, `open` and the `top` notes (id, kind and the
/// title cut to 80 characters, framed). `held`: the tasks `me` holds, when already read.
pub(crate) async fn summary_for(
    state: &crate::http::AppState,
    me: &Resolved,
    held: Option<&[crate::domain::Task]>,
) -> ToolResult {
    let Some(project) = me.project.as_ref().map(|p| p.id) else {
        return Ok(Value::Null);
    };
    let now = state.clock.now();
    let held = held.map(|tasks| {
        tasks
            .iter()
            .filter(|t| t.project_id == project && t.lease_expires_at.is_some_and(|e| e > now))
            .map(|t| t.id)
            .collect()
    });
    let s = knowledge::summary(&*state.store, project, me.session.id, held, now).await?;
    let mut labels = Labels::new(&*state.store);
    let mut top = Vec::with_capacity(s.top.len());
    for f in &s.top {
        let author = match f.author {
            Some(a) => labels.agent(a).await?,
            None => "human".to_string(),
        };
        let project = labels.project(f.project).await?;
        let title: String = if f.title.chars().count() > SUMMARY_TITLE_CHARS {
            let cut: String = f.title.chars().take(SUMMARY_TITLE_CHARS - 1).collect();
            format!("{cut}…")
        } else {
            f.title.clone()
        };
        top.push(json!({
            "id": f.id,
            "kind": f.kind.as_str(),
            "title": frame(f, &author, &project, &title),
        }));
    }
    Ok(json!({ "matching": s.matching, "open": s.open, "top": top }))
}

/// A note as the tools show it; the texts its author wrote are framed as theirs (the
/// owner's as the human frame). `rank`: why a listed note ranks where it does.
pub(crate) async fn finding_json(
    labels: &mut Labels<'_>,
    f: &Finding,
    rank: Option<&Ranked>,
) -> ToolResult {
    let author = match f.author {
        Some(a) => labels.agent(a).await?,
        None => "human".to_string(),
    };
    let project = labels.project(f.project).await?;
    let frame = |text: &str| frame(f, &author, &project, text);
    let doc = f.kind == FindingKind::Doc;
    let mut v = json!({
        "id": f.id,
        "kind": f.kind.as_str(),
        "status": f.status.as_str(),
        "pinned": f.pinned,
        "title": frame(&f.title),
        // A doc's body is read with knowledge_get, never listed.
        "body": (!doc && !f.body.is_empty()).then(|| frame(&f.body)),
        "evidence": f.evidence.as_deref().map(frame),
        "paths": f.paths,
        "symbol": f.symbol,
        "tags": f.tags,
        "task": f.task,
        "superseded_by": f.superseded_by,
        "author": author,
        "project": project,
        "created_at": timestamp(f.created_at),
        "updated_at": timestamp(f.updated_at),
    });
    if doc {
        v["version"] = json!(f.version);
        v["bytes"] = json!(f.bytes);
    }
    if let Some(r) = rank {
        let mut matched = Vec::new();
        if r.path_match {
            matched.push("path");
        }
        if r.task_match {
            matched.push("task");
        }
        if r.semantic_match {
            matched.push("meaning");
        }
        v["matched"] = json!(matched);
        v["stale"] = json!(r.stale);
    }
    Ok(v)
}

/// `knowledge_get`: one note or doc of a project, by id or a doc's name, a page of one
/// version of its body framed as its author's words, with every version's size.
pub(crate) async fn get_for(
    state: &crate::http::AppState,
    me: &Resolved,
    p: KnowledgeGetParams,
) -> ToolResult {
    let project = read_project(state, me, p.project.as_deref()).await?;
    let store = &*state.store;
    let id: FindingId = match (p.id.as_deref(), p.path.as_deref()) {
        (Some(id), None) => parse("finding", id)?,
        (None, Some(path)) => {
            let name = crate::store::normalise_path(path);
            let key = crate::store::fold_key(FindingKind::Doc, std::slice::from_ref(&name), None);
            let open = store
                .list_findings(&crate::store::FindingFilter {
                    project,
                    kind: Some(FindingKind::Doc),
                    status: None,
                    include_closed: false,
                    task: None,
                    tags: &[],
                    paths: &[],
                    query: None,
                    no_docs: false,
                    // The open doc of that name, exactly: at most one row.
                    fold_key: Some(key.as_deref().unwrap_or_default()),
                    limit: 1,
                })
                .await?;
            open.into_iter()
                .next()
                .map(|f| f.id)
                .ok_or_else(|| ToolError::invalid(format!("no open doc named {name:?}")))?
        }
        _ => return Err(ToolError::invalid("pass exactly one of `id` or `path`")),
    };
    let found = match store.get_finding(id).await? {
        // A note posted under a project since folded into this one reads as this one's.
        Some((f, events)) if store.get_project(f.project).await?.map(|p| p.id) == Some(project) => {
            Some((f, events))
        }
        _ => None,
    };
    let Some((f, events)) = found else {
        return Err(ToolError::invalid(format!(
            "no note or doc {id} in this project"
        )));
    };
    let versions = knowledge::versions(&f, &events);
    let current = versions.len() as i64;
    let n = p.version.unwrap_or(current);
    let Some(v) = versions.iter().find(|v| v.n == n) else {
        return Err(ToolError::invalid(format!(
            "version {n} does not exist; this one has 1 to {current}"
        )));
    };
    let page = knowledge::page(&v.body, p.from_line.unwrap_or(1), knowledge::PAGE_BYTES);
    let mut labels = Labels::new(store);
    let mut out = finding_json(&mut labels, &f, None).await?;
    let author = match v.author {
        Some(a) => labels.agent(a).await?,
        None => "human".to_string(),
    };
    let key = labels.project(f.project).await?;
    out["title"] = json!(frame_as(v.author, &author, &key, &v.title));
    out["body"] =
        json!((!page.text.is_empty()).then(|| frame_as(v.author, &author, &key, &page.text)));
    out["author"] = json!(author);
    out["version"] = json!(n);
    out["bytes"] = json!(v.body.len());
    out["lines"] = json!([page.lines.0, page.lines.1]);
    out["total_lines"] = json!(page.total_lines);
    out["next_line"] = json!(page.next_line);
    let mut listed = Vec::with_capacity(versions.len());
    for v in &versions {
        listed.push(json!({
            "n": v.n,
            "at": timestamp(v.at),
            "author": match v.author {
                Some(a) => labels.agent(a).await?,
                None => "human".to_string(),
            },
            "bytes": v.body.len(),
        }));
    }
    out["versions"] = json!(listed);
    Ok(out)
}

impl AxleMcp {
    pub(super) async fn knowledge_post_impl(
        &self,
        me: &Resolved,
        p: FindingPostParams,
    ) -> ToolResult {
        post_as(&self.state, me, p).await
    }

    pub(super) async fn knowledge_list_impl(
        &self,
        me: &Resolved,
        p: FindingListParams,
    ) -> ToolResult {
        list_for(&self.state, me, p).await
    }
}
