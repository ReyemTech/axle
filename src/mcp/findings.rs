//! `finding_post` and `finding_list`: the findings board's tools (rules in
//! `service::findings`). A note's title, body and evidence come back framed as their
//! author's words; `/v1/findings` returns the same objects ([`finding_json`]).

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AxleMcp, HUMAN_FRAME, Labels, ToolError, WRAP_HEAD, WRAP_TAIL, defuse, timestamp};
use crate::domain::{FindingId, ProjectId, TaskId};
use crate::service::findings::{
    self, FindingError, ListInput, PostInput, Posted, Ranked, SEARCH_MODE, SEMANTIC_MODE,
};
use crate::service::identity::Resolved;
use crate::store::{Finding, FindingKind};

/// What a note records.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingKindParam {
    Fact,
    Failed,
    PatchSummary,
    Suggestion,
}

impl From<FindingKindParam> for FindingKind {
    fn from(k: FindingKindParam) -> Self {
        match k {
            FindingKindParam::Fact => FindingKind::Fact,
            FindingKindParam::Failed => FindingKind::Failed,
            FindingKindParam::PatchSummary => FindingKind::PatchSummary,
            FindingKindParam::Suggestion => FindingKind::Suggestion,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindingPostParams {
    /// `fact` (how something works), `failed` (an approach that did not work),
    /// `patch_summary` (what a change did; needs `evidence`) or `suggestion`.
    pub kind: FindingKindParam,
    /// One line, at most 200 characters.
    pub title: String,
    /// At most 2000 characters.
    pub body: Option<String>,
    /// A commit sha, a PR URL or `#n`, or `test:<name>` (at most 500 characters). Required
    /// for `patch_summary`.
    pub evidence: Option<String>,
    /// Repo-relative files or directories the note is about (at most 8, no spaces).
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
}

type ToolResult = Result<Value, ToolError>;

impl From<FindingError> for ToolError {
    fn from(e: FindingError) -> Self {
        match e {
            FindingError::Invalid(m) => ToolError::Invalid(m),
            FindingError::Store(e) => e.into(),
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
        .ok_or_else(|| ToolError::invalid("findings belong to a project; this session has none"))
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
    let Posted { posted, resolved } = findings::post(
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
        "superseded": posted.superseded,
        "resolved": resolved,
    }))
}

/// Lists for `me`, ranked by its reservations and held tasks when the params name none.
pub(crate) async fn list_for(
    state: &crate::http::AppState,
    me: &Resolved,
    p: FindingListParams,
) -> ToolResult {
    let project = home(me)?;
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
    let context = findings::caller_context(&*state.store, project, me.session.id, now).await?;
    let ranked = findings::list(&*state.store, project, &input, context, now).await?;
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
    match f.author {
        Some(_) => format!(
            "{WRAP_HEAD} {author} in {project}] {} {WRAP_TAIL}",
            defuse(text)
        ),
        None => format!("{HUMAN_FRAME} {}", defuse(text)),
    }
}

/// Longest title, in characters, a summary shows (before its frame).
const SUMMARY_TITLE_CHARS: usize = 80;

/// The board's summary for `me` (`whoami`'s `findings`, `/v1/findings/summary`): `null`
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
    let s = findings::summary(&*state.store, project, me.session.id, held, now).await?;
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
    let mut v = json!({
        "id": f.id,
        "kind": f.kind.as_str(),
        "status": f.status.as_str(),
        "pinned": f.pinned,
        "title": frame(&f.title),
        "body": (!f.body.is_empty()).then(|| frame(&f.body)),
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

impl AxleMcp {
    pub(super) async fn finding_post_impl(
        &self,
        me: &Resolved,
        p: FindingPostParams,
    ) -> ToolResult {
        post_as(&self.state, me, p).await
    }

    pub(super) async fn finding_list_impl(
        &self,
        me: &Resolved,
        p: FindingListParams,
    ) -> ToolResult {
        list_for(&self.state, me, p).await
    }
}
