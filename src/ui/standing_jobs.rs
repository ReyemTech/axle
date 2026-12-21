//! A project's Standing jobs page (`/ui/projects/{id}/jobs`): each job routes a kind of task
//! to one pinned agent with standing instructions (`store::standing_jobs`). It grants no
//! permissions. Create, edit (name, instructions, the pinned agent, the attached task
//! sources), enable and disable.

use std::collections::HashMap;

use askama::Template;
use axum::Extension;
use axum::extract::{Path, RawForm, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};

use super::SessionCtx;
use super::components::{Nav, PickerOptions, Shell};
use super::projects::project_of;
use super::views::{UiError, UiResult, html};
use crate::domain::{AgentId, Project, StandingJobId};
use crate::http::AppState;
use crate::store::{
    OPTION_LIMIT_MAX, OptionSearch, StandingJob, StandingJobDraft, StandingJobSource,
    StandingJobWrite,
};

/// The longest job name, in characters.
const NAME_MAX: usize = 80;
/// The longest standing instructions, in characters.
const INSTRUCTIONS_MAX: usize = 8000;
/// The agent picker's value that keeps a pin no listed agent matches.
const KEEP_PIN: &str = "keep";

#[derive(Template)]
#[template(path = "standing_jobs.html")]
struct JobsPage {
    shell: Shell,
    project_id: String,
    project_name: String,
    error: Option<String>,
    /// "2 in this project".
    jobs_note: String,
    jobs: Vec<JobRow>,
    new_job: JobForm,
}

struct JobRow {
    id: String,
    name: String,
    enabled: bool,
    /// "claude-code@mac", or "No agent pinned".
    agent: String,
    pinned: bool,
    /// The attached sources' labels.
    sources: Vec<String>,
    instructions: String,
    /// The `work.schedules` entries that name this job, by name.
    schedules: Vec<JobSchedule>,
    form: JobForm,
}

/// A recurring schedule that names a job, read-only here (edited in settings).
struct JobSchedule {
    name: String,
    /// "Repeats daily 09:00", or "Cron 0 9 * * mon-fri".
    cadence: String,
    /// The settings editor's "Next run" line.
    next: String,
}

/// The project's `work.schedules` grouped by the job name each names: one settings read
/// per render, none per job.
async fn schedules_by_job(
    state: &AppState,
    project: &Project,
) -> UiResult<HashMap<String, Vec<JobSchedule>>> {
    let effective = crate::service::settings::effective(&*state.store, Some(project.id)).await?;
    let now = state.clock.local_now();
    let mut out: HashMap<String, Vec<JobSchedule>> = HashMap::new();
    let value = effective.get("work.schedules").map(|e| &e.value);
    for (name, s) in value.and_then(|v| v.as_object()).into_iter().flatten() {
        let Some(job) = s.get("job").and_then(|j| j.as_str()) else {
            continue;
        };
        let when = s.get("when").and_then(|w| w.as_str()).unwrap_or_default();
        let preset = matches!(
            when.split_whitespace()
                .next()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("daily" | "weekly" | "monthly")
        );
        out.entry(job.to_string()).or_default().push(JobSchedule {
            name: name.clone(),
            cadence: format!("{} {when}", if preset { "Repeats" } else { "Cron" }),
            next: super::settings::next_run(when, now).0,
        });
    }
    for list in out.values_mut() {
        list.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Ok(out)
}

struct JobForm {
    /// `new`, or the job's id: makes the form's ids unique.
    key: String,
    action: String,
    submit: &'static str,
    name: String,
    instructions: String,
    close_issue_on_cancel: bool,
    agents: PickerOptions,
    /// The picker's server search over the project's agents.
    agents_src: String,
    sources: Vec<SourceCheck>,
    /// Open the edit disclosure (a refused save comes back open).
    open: bool,
}

struct SourceCheck {
    value: String,
    label: String,
    checked: bool,
    /// The other job it routes to now, which attaching here replaces.
    elsewhere: Option<String>,
}

/// What a refused save sent, shown again in its form with the reason.
struct Refused {
    key: String,
    error: String,
    sent: Sent,
}

/// A job form's fields as posted.
#[derive(Default)]
struct Sent {
    name: String,
    instructions: String,
    close_issue_on_cancel: bool,
    agent: String,
    sources: Vec<String>,
}

impl Sent {
    fn parse(raw: &[u8]) -> UiResult<Sent> {
        let fields: Vec<(String, String)> =
            serde_urlencoded::from_bytes(raw).map_err(|_| UiError::BadRequest("Bad form."))?;
        let mut sent = Sent::default();
        for (k, v) in fields {
            match k.as_str() {
                "name" => sent.name = v,
                "instructions" => sent.instructions = v,
                "close_issue_on_cancel" => sent.close_issue_on_cancel = v == "on",
                "agent" => sent.agent = v,
                "source" => sent.sources.push(v),
                _ => {}
            }
        }
        Ok(sent)
    }
}

fn source_value(s: &StandingJobSource) -> String {
    format!("{}:{}", s.source, s.host)
}

fn source_label(s: &StandingJobSource) -> String {
    match s.source.as_str() {
        "github" => format!("GitHub issues ({})", s.host),
        other => format!("{other} ({})", s.host),
    }
}

/// The words for a job's pin.
fn pin_label(host: Option<&str>, harness: Option<&str>) -> Option<String> {
    match (host, harness) {
        (Some(host), Some(harness)) => Some(super::options::agent_label(harness, host)),
        (Some(host), None) => Some(format!("any harness on {host}")),
        (None, Some(harness)) => Some(format!("{harness} on any host")),
        (None, None) => None,
    }
}

/// Whether an agent on `host` with `harness` in the job's project is the one it pins.
pub fn pins(job: &StandingJob, host: &str, harness: &str) -> bool {
    (job.pin_host.is_some() || job.pin_harness.is_some())
        && job.pin_host.as_deref().is_none_or(|h| h == host)
        && job.pin_harness.as_deref().is_none_or(|h| h == harness)
}

/// The project's agents the picker lists first (it searches the server for the rest).
async fn project_agents(
    state: &AppState,
    project: &Project,
) -> UiResult<Vec<crate::domain::Agent>> {
    Ok(state
        .store
        .agent_options(&OptionSearch {
            project: Some(project.id),
            text: None,
            limit: OPTION_LIMIT_MAX,
        })
        .await?
        .into_iter()
        .map(|m| m.agent)
        .collect())
}

/// The agent picker's options: no pin, the project's agents, and the job's current pin when
/// no listed agent is it. `chosen` is the selected value.
fn agent_choices(
    agents: &[crate::domain::Agent],
    current: Option<&StandingJob>,
    chosen: &str,
) -> PickerOptions {
    let mut out = PickerOptions::new().option("", "No agent pinned", chosen.is_empty());
    if let Some(job) = current
        && let Some(label) = pin_label(job.pin_host.as_deref(), job.pin_harness.as_deref())
        && !agents.iter().any(|a| pin_is(job, a))
    {
        out = out.option(
            KEEP_PIN,
            format!("{label} (current pin)"),
            chosen == KEEP_PIN,
        );
    }
    for a in agents {
        let id = a.id.to_string();
        let selected = chosen == id;
        out = out.option(
            id,
            super::options::agent_label(&a.harness, &a.host),
            selected,
        );
    }
    out
}

/// Whether `job` pins exactly agent `a` (its host and harness both).
fn pin_is(job: &StandingJob, a: &crate::domain::Agent) -> bool {
    job.pin_host.as_deref() == Some(a.host.as_str())
        && job.pin_harness.as_deref() == Some(a.harness.as_str())
}

/// The picker value a saved job starts with.
fn chosen_of(job: &StandingJob, agents: &[crate::domain::Agent]) -> String {
    match agents.iter().find(|a| pin_is(job, a)) {
        Some(a) => a.id.to_string(),
        None if job.pin_host.is_some() || job.pin_harness.is_some() => KEEP_PIN.into(),
        None => String::new(),
    }
}

async fn render(
    state: &AppState,
    session: &SessionCtx,
    project: &Project,
    refused: Option<Refused>,
) -> UiResult<Response> {
    let jobs = state.store.list_standing_jobs(project.id).await?;
    let sources = state.store.list_standing_job_sources(project.id).await?;
    let mut schedules = schedules_by_job(state, project).await?;
    let mut agents = project_agents(state, project).await?;
    // A refused save keeps its chosen agent even when the capped list leaves it out (one
    // picked through the server search): a picker always renders its chosen value.
    if let Some(id) = refused
        .as_ref()
        .and_then(|r| r.sent.agent.trim().parse::<AgentId>().ok())
        && !agents.iter().any(|a| a.id == id)
        && let Some(agent) = state.store.get_agent(id).await?
    {
        agents.push(agent);
    }
    let names: HashMap<StandingJobId, &str> =
        jobs.iter().map(|j| (j.id, j.name.as_str())).collect();
    let id = project.id.to_string();
    let form = |job: Option<&StandingJob>| -> JobForm {
        let key = job.map_or_else(|| "new".to_string(), |j| j.id.to_string());
        let sent = refused.as_ref().filter(|r| r.key == key).map(|r| &r.sent);
        let checks = sources
            .iter()
            .map(|s| {
                let value = source_value(s);
                let mine = job.is_some_and(|j| s.standing_job_id == Some(j.id));
                SourceCheck {
                    checked: sent.map_or(mine, |sent| sent.sources.contains(&value)),
                    elsewhere: s
                        .standing_job_id
                        .filter(|other| job.is_none_or(|j| j.id != *other))
                        .and_then(|other| names.get(&other).map(|n| n.to_string())),
                    label: source_label(s),
                    value,
                }
            })
            .collect();
        let chosen = match (sent, job) {
            (Some(sent), _) => sent.agent.clone(),
            (None, Some(j)) => chosen_of(j, &agents),
            (None, None) => String::new(),
        };
        JobForm {
            action: match job {
                Some(j) => format!("/ui/projects/{id}/jobs/{}", j.id),
                None => format!("/ui/projects/{id}/jobs"),
            },
            submit: if job.is_some() {
                "Save standing job"
            } else {
                "Create standing job"
            },
            name: sent.map_or_else(
                || job.map(|j| j.name.clone()).unwrap_or_default(),
                |s| s.name.clone(),
            ),
            instructions: sent.map_or_else(
                || job.map(|j| j.instructions.clone()).unwrap_or_default(),
                |s| s.instructions.clone(),
            ),
            close_issue_on_cancel: sent.map_or_else(
                || job.is_some_and(|j| j.close_issue_on_cancel),
                |s| s.close_issue_on_cancel,
            ),
            agents: agent_choices(&agents, job, &chosen),
            agents_src: format!("/ui/options/agents?project={id}&q="),
            sources: checks,
            open: sent.is_some(),
            key,
        }
    };
    let rows = jobs
        .iter()
        .map(|j| JobRow {
            id: j.id.to_string(),
            name: j.name.clone(),
            enabled: j.enabled,
            agent: pin_label(j.pin_host.as_deref(), j.pin_harness.as_deref())
                .unwrap_or_else(|| "No agent pinned".into()),
            pinned: j.pin_host.is_some() || j.pin_harness.is_some(),
            sources: sources
                .iter()
                .filter(|s| s.standing_job_id == Some(j.id))
                .map(source_label)
                .collect(),
            instructions: j.instructions.clone(),
            schedules: schedules.remove(&j.name).unwrap_or_default(),
            form: form(Some(j)),
        })
        .collect::<Vec<_>>();
    let new_job = form(None);
    let page = JobsPage {
        shell: Shell::load(state, session, Nav::Projects).await?,
        project_id: id,
        project_name: project.display_name.clone(),
        error: refused.as_ref().map(|r| r.error.clone()),
        jobs_note: format!("{} in this project", jobs.len()),
        new_job,
        jobs: rows,
    };
    let status = if page.error.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    Ok((status, html(&page)?).into_response())
}

pub async fn page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    render(&state, &session, &project, None).await
}

/// The job `job` of `project` (or of a project folded into it).
async fn job_of(state: &AppState, project: &Project, job: &str) -> UiResult<StandingJob> {
    let job: StandingJobId = job
        .parse()
        .map_err(|_| UiError::NotFound("No such standing job."))?;
    state
        .store
        .list_standing_jobs(project.id)
        .await?
        .into_iter()
        .find(|j| j.id == job)
        .ok_or(UiError::NotFound("No such standing job."))
}

/// The pin a save asks for: `Ok((host, harness))`, or the reason it is refused.
async fn pin_of(
    state: &AppState,
    project: &Project,
    current: Option<&StandingJob>,
    agent: &str,
) -> UiResult<Result<(Option<String>, Option<String>), String>> {
    let agent = agent.trim();
    if agent.is_empty() {
        return Ok(Ok((None, None)));
    }
    if agent == KEEP_PIN {
        return Ok(Ok(current.map_or((None, None), |j| {
            (j.pin_host.clone(), j.pin_harness.clone())
        })));
    }
    let found = match agent.parse::<AgentId>() {
        Ok(id) => state.store.get_agent(id).await?,
        Err(_) => None,
    };
    Ok(match found {
        Some(a) if a.project_id == Some(project.id) => Ok((Some(a.host), Some(a.harness))),
        _ => Err(format!(
            "Choose an agent of {} to pin, or No agent pinned.",
            project.display_name
        )),
    })
}

/// Saves a new job (`current` `None`) or edits `current`; a refused save shows the page
/// again with what was typed.
async fn save(
    state: &AppState,
    session: &SessionCtx,
    project: &Project,
    current: Option<StandingJob>,
    sent: Sent,
) -> UiResult<Response> {
    let key = current
        .as_ref()
        .map_or_else(|| "new".to_string(), |j| j.id.to_string());
    let refuse = |error: String, sent: Sent| Refused { key, error, sent };
    let name = sent.name.trim().to_string();
    let instructions = sent.instructions.trim().to_string();
    let invalid = if name.is_empty() {
        Some("Enter a name for the standing job.".to_string())
    } else if name.chars().count() > NAME_MAX {
        Some(format!("A name is at most {NAME_MAX} characters."))
    } else if instructions.chars().count() > INSTRUCTIONS_MAX {
        Some(format!(
            "Standing instructions are at most {INSTRUCTIONS_MAX} characters."
        ))
    } else {
        None
    };
    if let Some(error) = invalid {
        return render(state, session, project, Some(refuse(error, sent))).await;
    }
    let (pin_host, pin_harness) =
        match pin_of(state, project, current.as_ref(), &sent.agent).await? {
            Ok(pin) => pin,
            Err(error) => return render(state, session, project, Some(refuse(error, sent))).await,
        };
    // Only this project's sources can be attached; anything else in the form is ignored.
    let known = state.store.list_standing_job_sources(project.id).await?;
    let attach: Vec<(String, String)> = known
        .iter()
        .filter(|s| sent.sources.contains(&source_value(s)))
        .map(|s| (s.source.clone(), s.host.clone()))
        .collect();
    // The job and its sources are one write: a failed save changes neither.
    let draft = StandingJobDraft {
        id: current.as_ref().map_or_else(StandingJobId::new, |j| j.id),
        project: project.id,
        name: &name,
        instructions: &instructions,
        pin_host: pin_host.as_deref(),
        pin_harness: pin_harness.as_deref(),
        close_issue_on_cancel: sent.close_issue_on_cancel,
        sources: Some(&attach),
        now: state.clock.now(),
    };
    let written = match current {
        Some(_) => state.store.update_standing_job(&draft).await?,
        None => state.store.create_standing_job(&draft).await?,
    };
    let job = match written {
        StandingJobWrite::Saved(job) => job,
        StandingJobWrite::NameTaken => {
            let error = format!(
                "{} already has a standing job named {name}.",
                project.display_name
            );
            return render(state, session, project, Some(refuse(error, sent))).await;
        }
        StandingJobWrite::NotFound => return Err(UiError::NotFound("No such standing job.")),
    };
    Ok(Redirect::to(&format!("/ui/projects/{}/jobs#job-{}", project.id, job.id)).into_response())
}

pub async fn create(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path(id): Path<String>,
    RawForm(raw): RawForm,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    save(&state, &session, &project, None, Sent::parse(&raw)?).await
}

pub async fn update(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Path((id, job)): Path<(String, String)>,
    RawForm(raw): RawForm,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    let job = job_of(&state, &project, &job).await?;
    save(&state, &session, &project, Some(job), Sent::parse(&raw)?).await
}

#[derive(serde::Deserialize)]
pub struct EnabledForm {
    enabled: String,
}

pub async fn set_enabled(
    State(state): State<AppState>,
    Path((id, job)): Path<(String, String)>,
    axum::extract::Form(form): axum::extract::Form<EnabledForm>,
) -> UiResult<Response> {
    let project = project_of(&state, &id).await?;
    let job = job_of(&state, &project, &job).await?;
    let enabled = match form.enabled.as_str() {
        "on" => true,
        "off" => false,
        _ => return Err(UiError::BadRequest("Bad form.")),
    };
    state
        .store
        .set_standing_job_enabled(job.id, enabled, state.clock.now())
        .await?;
    Ok(Redirect::to(&format!("/ui/projects/{}/jobs#job-{}", project.id, job.id)).into_response())
}
