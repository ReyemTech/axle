//! Server search for pickers over big lists (`picker::select`'s `src`, DESIGN.md "Picker").
//!
//! `GET /ui/options/{kind}?q=&limit=&project=&exclude=` answers with a fragment of
//! `<option>` elements (in `<optgroup>`s where a group is natural), every value escaped by
//! askama. `static/picker.js` appends the typed text to a picker's `data-picker-src`, so a
//! `src` ends in `q=`, e.g. `/ui/options/tasks?project=&q=`.
//!
//! Kinds: `agents` (value: agent id, grouped by home project), `recipients` (the New message
//! "To" values: `project:<id>` then `agent:<id>`), `tasks` (value: task id, grouped by
//! project), `repos` (value: `owner/name` of each project with a git key) and `projects`
//! (value: project id).
//!
//! Like any page, `project` absent means the remembered scope (`nav::scoped_project`) and
//! blank means All projects; it narrows agents (home project), recipients' agents and tasks
//! (their project or one they span). An unknown project matches nothing. `limit` defaults to
//! [`DEFAULT_LIMIT`] and is capped at [`OPTION_LIMIT_MAX`]. A blank `q` lists the top rows.
//!
//! Matching ignores case and, for projects and repositories (matched here), accents too,
//! folded as `picker.js` folds (NFD, combining marks dropped, lowercase). Agents and tasks are
//! matched by the store (`Store::agent_options`, `Store::task_options`): case-insensitive,
//! accents as typed. Rows whose name starts with the text come first, then the most recently
//! active (agents: latest tool call; tasks: last update; projects: newest).

use askama::Template;
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

use crate::delivery::links::repo_of_key;
use crate::domain::{Project, ProjectId, TaskId, short_id};
use crate::http::AppState;
use crate::store::{OPTION_LIMIT_MAX, OptionSearch};
use crate::ui::SessionCtx;
use crate::ui::components::PickerOptions;
use crate::ui::views::{BoardQuery, Labels, UiError, UiResult, board_filter, html};

/// Rows a search returns when `limit` is not given.
pub const DEFAULT_LIMIT: u32 = 20;
/// The group of a recipient project (the New message "To" picker's first group).
pub const RECIPIENT_PROJECTS: &str = "Everyone in a project";
/// The group of a recipient agent.
pub const RECIPIENT_AGENTS: &str = "An agent";

#[derive(Deserialize, Default)]
pub struct OptionsQuery {
    #[serde(default)]
    q: String,
    /// Rows wanted; a value that is not a number is the default.
    #[serde(default)]
    limit: Option<String>,
    /// A project id or key; blank is All projects; absent is the remembered scope.
    #[serde(default)]
    project: Option<String>,
    /// A task id to leave out (the task page's own task).
    #[serde(default)]
    exclude: Option<String>,
}

/// The `<option>` fragment.
#[derive(Template)]
#[template(path = "_options.html")]
struct OptionsFragment {
    options: PickerOptions,
}

/// `text` folded for matching the way `picker.js` folds: canonical decomposition, combining
/// marks (U+0300–U+036F) dropped, lowercase.
pub fn fold(text: &str) -> String {
    text.nfd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .collect::<String>()
        .to_lowercase()
}

/// How well `needle` (folded) matches any of `names`: 0 a prefix, 1 a substring, `None`
/// no match. A blank needle matches everything as a prefix.
fn rank(needle: &str, names: &[&str]) -> Option<u8> {
    if needle.is_empty() {
        return Some(0);
    }
    let folded: Vec<String> = names.iter().map(|n| fold(n)).collect();
    if folded.iter().any(|n| n.starts_with(needle)) {
        Some(0)
    } else if folded.iter().any(|n| n.contains(needle)) {
        Some(1)
    } else {
        None
    }
}

/// `limit` as given, else the default; at least 1, at most `OPTION_LIMIT_MAX`.
fn limit_of(raw: Option<&str>) -> u32 {
    raw.and_then(|l| l.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, OPTION_LIMIT_MAX)
}

/// The repository (`owner/name`, lowercased as the engine stores it) of a project with a git
/// key, by the same rule as delivery (`repo_of_key`: `github.com/acme/mono/web` is
/// `acme/mono`); `None` for a local project.
pub fn repo_of(p: &Project) -> Option<String> {
    if p.local_host.is_some() || p.key.starts_with("local/") {
        return None;
    }
    repo_of_key(&p.key).map(|r| format!("{}/{}", r.owner, r.name))
}

/// The task a pasted id or link names (`…/ui/tasks/<id>`), like the link forms accept.
pub(super) fn pasted_task(raw: &str) -> Option<TaskId> {
    let raw = raw.trim().split(['?', '#']).next().unwrap_or_default();
    raw.trim_end_matches('/').rsplit('/').next()?.parse().ok()
}

/// The label of a task option: its title, short id and status.
pub fn task_label(title: &str, id: TaskId, status: &str) -> String {
    format!("{title} ({}, {status})", short_id(id))
}

/// The label of an agent option.
pub fn agent_label(harness: &str, host: &str) -> String {
    format!("{harness}@{host}")
}

/// Projects matching `needle` (folded) by name or key, best first: prefixes, then newest.
fn ranked_projects<'a>(all: &'a [&'a Project], needle: &str) -> Vec<&'a Project> {
    let mut hits: Vec<(u8, &Project)> = all
        .iter()
        .filter_map(|p| rank(needle, &[&p.display_name, &p.key]).map(|r| (r, *p)))
        .collect();
    hits.sort_by(|(ra, a), (rb, b)| {
        ra.cmp(rb)
            .then(b.created_at.cmp(&a.created_at))
            .then(a.display_name.cmp(&b.display_name))
    });
    hits.into_iter().map(|(_, p)| p).collect()
}

/// The words of a project search: folded, split on spaces and on the separators a label or
/// key carries (`›`, `/`), so `acme axle`, `acme › axle` and `acme/axle` all search for
/// `acme` and `axle`.
fn search_words(text: &str) -> Vec<String> {
    fold(text)
        .split(|c: char| c.is_whitespace() || c == '›' || c == '/')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Projects whose org, name or key holds every word of `text` (`search_words`), best first:
/// a word that starts the org or the name, then by label. A blank `text` lists them all by
/// label.
pub fn labelled_projects<'a>(all: &[&'a Project], text: &str) -> Vec<&'a Project> {
    let words = search_words(text);
    let mut hits: Vec<(u8, String, &Project)> = all
        .iter()
        .filter_map(|p| {
            let org = fold(crate::domain::project_org(&p.key).unwrap_or_default());
            let name = fold(&p.display_name);
            let key = fold(&p.key);
            let fields = [&org, &name, &key];
            if !words
                .iter()
                .all(|w| fields.iter().any(|f| f.contains(w.as_str())))
            {
                return None;
            }
            let prefix = words
                .iter()
                .any(|w| org.starts_with(w.as_str()) || name.starts_with(w.as_str()));
            let rank = if words.is_empty() || prefix { 0 } else { 1 };
            Some((rank, p.label(), *p))
        })
        .collect();
    hits.sort_by(|(ra, la, a), (rb, lb, b)| ra.cmp(rb).then(la.cmp(lb)).then(a.key.cmp(&b.key)));
    hits.into_iter().map(|(_, _, p)| p).collect()
}

/// A task picker's first options (a page's own select, with `src` = [`task_src`]): a blank
/// placeholder (selected when nothing is chosen, so a required picker needs a choice) and
/// the chosen task (`chosen`: what a refused form sent, kept as sent when it names no task).
/// The picker searches the server for every other task, so the page reads nothing for it
/// unless a form came back refused.
pub(super) async fn task_choices(
    state: &AppState,
    labels: &Labels<'_>,
    chosen: &str,
) -> UiResult<PickerOptions> {
    let chosen = chosen.trim();
    let out = PickerOptions::new().option("", "", chosen.is_empty());
    if chosen.is_empty() {
        return Ok(out);
    }
    let found = match pasted_task(chosen) {
        Some(id) => state.store.get_task(id).await?,
        None => None,
    };
    Ok(match found {
        Some(t) => out.grouped(
            labels.project(t.project_id).name,
            t.id,
            task_label(&t.title, t.id, t.status.as_str()),
            true,
        ),
        None => out.option(chosen, chosen, true),
    })
}

/// The `src` of a task picker on `exclude`'s page: every project's tasks but that one.
pub fn task_src(exclude: TaskId) -> String {
    format!("/ui/options/tasks?project=&exclude={exclude}&q=")
}

/// A repository filter's first options: "Any repository" (blank) and the chosen repository
/// (even one no project has). The picker searches the server for the projects' repositories.
pub(super) fn repo_choices(chosen: &str) -> PickerOptions {
    let out = PickerOptions::new().option("", "Any repository", chosen.is_empty());
    if chosen.is_empty() {
        out
    } else {
        out.option(chosen, chosen, true)
    }
}

/// `GET /ui/options/{kind}`: a picker's server search (see the module docs).
pub async fn options(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(kind): Path<String>,
    Query(q): Query<OptionsQuery>,
) -> UiResult<Response> {
    let limit = limit_of(q.limit.as_deref());
    let text = q.q.trim().to_string();
    let needle = fold(&text);
    let labels = Labels::load(&*state.store).await?;
    // Every live project, by name (merged projects are folded into another).
    let mut all: Vec<&Project> = labels.projects.values().collect();
    all.sort_by(|a, b| a.display_name.cmp(&b.display_name).then(a.key.cmp(&b.key)));

    // The project filter; `Err(())` when it names no project (nothing matches).
    let project = super::nav::scoped_project(&state, &session, q.project.clone()).await?;
    let project: Result<Option<ProjectId>, ()> = match board_filter(
        &*state.store,
        &BoardQuery {
            project,
            expand: None,
            priority: None,
        },
    )
    .await
    {
        Ok(p) => Ok(p.map(|p| p.id)),
        Err(UiError::NotFound(_)) => Err(()),
        Err(e) => return Err(e),
    };
    let search = |project: Option<ProjectId>, limit: u32| OptionSearch {
        project,
        text: (!text.is_empty()).then(|| text.clone()),
        limit,
    };

    let mut out = PickerOptions::new();
    match kind.as_str() {
        "agents" => {
            if let Ok(project) = project {
                for m in state.store.agent_options(&search(project, limit)).await? {
                    let group = m
                        .agent
                        .project_id
                        .map(|p| labels.project(p).name)
                        .unwrap_or_else(|| "no project".into());
                    out = out.grouped(
                        group,
                        m.agent.id,
                        agent_label(&m.agent.harness, &m.agent.host),
                        false,
                    );
                }
            }
        }
        "recipients" => {
            let projects = ranked_projects(&all, &needle);
            let mut left = limit;
            for p in projects.iter().take(limit as usize) {
                out = out.grouped(
                    RECIPIENT_PROJECTS,
                    format!("project:{}", p.id),
                    &p.display_name,
                    false,
                );
                left -= 1;
            }
            if let (Ok(project), true) = (project, left > 0) {
                for m in state.store.agent_options(&search(project, left)).await? {
                    let home = m
                        .agent
                        .project_id
                        .map(|p| format!(" · {}", labels.project(p).name))
                        .unwrap_or_default();
                    out = out.grouped(
                        RECIPIENT_AGENTS,
                        format!("agent:{}", m.agent.id),
                        format!("{}{home}", agent_label(&m.agent.harness, &m.agent.host)),
                        false,
                    );
                }
            }
        }
        "tasks" => {
            if let Ok(project) = project {
                let exclude: Option<TaskId> = q.exclude.as_deref().and_then(pasted_task);
                let mut rows = Vec::new();
                // A pasted id or link names its task first.
                if let Some(id) = pasted_task(&text)
                    && Some(id) != exclude
                    && let Some(t) = state.store.get_task(id).await?
                {
                    let spans = match project {
                        None => true,
                        Some(p) => {
                            t.project_id == p || state.store.task_projects(t.id).await?.contains(&p)
                        }
                    };
                    if spans {
                        rows.push((t.id, t.project_id, t.title, t.status));
                    }
                }
                if rows.is_empty() {
                    // One more than wanted, in case the excluded task is among them.
                    for m in state
                        .store
                        .task_options(&search(project, limit + 1))
                        .await?
                    {
                        if Some(m.id) != exclude {
                            rows.push((m.id, m.project_id, m.title, m.status));
                        }
                    }
                }
                for (id, project, title, status) in rows.into_iter().take(limit as usize) {
                    out = out.grouped(
                        labels.project(project).name,
                        id,
                        task_label(&title, id, status.as_str()),
                        false,
                    );
                }
            }
        }
        "repos" => {
            // Newest project first within a rank, one row per repository.
            let mut seen = std::collections::BTreeSet::new();
            let mut repos: Vec<(u8, String)> = ranked_projects(&all, "")
                .into_iter()
                .filter_map(repo_of)
                .filter(|r| seen.insert(r.clone()))
                .filter_map(|r| rank(&needle, &[&r]).map(|k| (k, r)))
                .collect();
            repos.sort_by_key(|(k, _)| *k);
            for (_, repo) in repos.into_iter().take(limit as usize) {
                out = out.option(&repo, &repo, false);
            }
        }
        "projects" => {
            // Listed projects only (not hidden, still visible to an installation), labelled
            // and matched as `org › name`.
            let listed: Vec<&Project> = all.iter().copied().filter(|p| p.listed()).collect();
            for p in labelled_projects(&listed, &text)
                .into_iter()
                .take(limit as usize)
            {
                out = out.option(p.id, p.label(), false);
            }
        }
        _ => return Err(UiError::NotFound("No such option list.")),
    }
    html(&OptionsFragment { options: out })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_drops_accents_and_case_like_picker_js() {
        assert_eq!(fold("Señal Ünïcode"), "senal unicode");
        assert_eq!(fold("ÉCOLE"), "ecole");
    }

    #[test]
    fn rank_prefers_prefixes() {
        assert_eq!(rank("sen", &["Señal"]), Some(0));
        assert_eq!(rank("nal", &["Señal"]), Some(1));
        assert_eq!(rank("x", &["Señal", "reyem/senal"]), None);
        assert_eq!(rank("", &["anything"]), Some(0));
    }

    #[test]
    fn limit_defaults_and_caps() {
        assert_eq!(limit_of(None), DEFAULT_LIMIT);
        assert_eq!(limit_of(Some("abc")), DEFAULT_LIMIT);
        assert_eq!(limit_of(Some("0")), 1);
        assert_eq!(limit_of(Some("5")), 5);
        assert_eq!(limit_of(Some("999")), OPTION_LIMIT_MAX);
    }

    #[test]
    fn pasted_task_reads_ids_and_links() {
        let id = TaskId::new();
        assert_eq!(pasted_task(&id.to_string()), Some(id));
        assert_eq!(
            pasted_task(&format!("https://axle.example/ui/tasks/{id}/?x=1#t")),
            Some(id)
        );
        assert_eq!(pasted_task("fix the build"), None);
    }
}
