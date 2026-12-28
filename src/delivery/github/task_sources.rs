//! GitHub Issues adapter for the source-neutral task import boundary.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use serde::Deserialize;
use time::OffsetDateTime;

use super::client::{GithubClient, GithubIssue};
use crate::clock::Clock;
use crate::delivery::links::RepoRef;
use crate::domain::{Priority, Project};
use crate::service::task_sources::{
    SourceHint, TaskSourceAdapter, TaskSourceError, TaskSourceService,
};
use crate::service::tasks::NewTask;
use crate::store::TaskSourceEffectClaim;
use crate::store::{ExternalRefDraft, Store, TaskSourceConfig};

const SOURCE: &str = "github";
/// The `any` trigger's reconcile looks back at most this far (`reconcile_since`).
const ANY_RECONCILE_WINDOW: time::Duration = time::Duration::days(7);

#[derive(Debug, Deserialize)]
struct BindingConfig {
    repo: String,
    #[serde(default)]
    status_field: Option<String>,
    #[serde(default)]
    todo_value: Option<String>,
    #[serde(default)]
    priority_labels: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
enum Trigger {
    Label(String),
    ProjectStatus {
        field: String,
        todo: String,
    },
    /// Every issue opened since the binding was last saved (`matches_trigger`).
    Any,
}

#[derive(Debug, Clone)]
struct Binding {
    config: TaskSourceConfig,
    project: Project,
    repo: RepoRef,
    trigger: Trigger,
    priority_labels: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
struct Candidate {
    binding: Binding,
    number: i64,
}

/// The GitHub Issues adapter. All source state comes from fresh API reads; webhook hints are
/// selectors only. `host` is derived from the configured GitHub API URL by its caller.
pub struct GithubTaskSource {
    store: Arc<dyn Store>,
    client: Arc<GithubClient>,
    imports: Arc<TaskSourceService>,
    clock: Arc<dyn Clock>,
    host: String,
}

impl GithubTaskSource {
    pub fn new(
        store: Arc<dyn Store>,
        client: Arc<GithubClient>,
        imports: Arc<TaskSourceService>,
        clock: Arc<dyn Clock>,
        host: impl Into<String>,
    ) -> Self {
        Self {
            store,
            client,
            imports,
            clock,
            host: host.into(),
        }
    }

    /// The enabled bindings of this host, only those of `only` when given: the repository
    /// filter runs before each binding's project read, so a webhook reads one project per
    /// binding of its repository, not one per binding of the host.
    async fn bindings(&self, only: Option<&RepoRef>) -> Result<Vec<Binding>, TaskSourceError> {
        let configs = self
            .store
            .list_task_source_configs(SOURCE, &self.host)
            .await?;
        let mut bindings = Vec::new();
        for config in configs.into_iter().filter(|c| c.enabled) {
            let Ok(raw) = serde_json::from_str::<BindingConfig>(&config.config_json) else {
                continue;
            };
            let Some(repo) = RepoRef::parse(&raw.repo) else {
                continue;
            };
            if only.is_some_and(|only| *only != repo) {
                continue;
            }
            let trigger = if let Some(label) = config.trigger.strip_prefix("label:") {
                let label = label.trim();
                if label.is_empty() {
                    continue;
                }
                Trigger::Label(label.to_string())
            } else if config.trigger == "any" {
                Trigger::Any
            } else if config.trigger == "project_status" {
                let (Some(field), Some(todo)) = (raw.status_field, raw.todo_value) else {
                    continue;
                };
                if config.external_project_id.trim().is_empty()
                    || field.trim().is_empty()
                    || todo.trim().is_empty()
                {
                    continue;
                }
                Trigger::ProjectStatus { field, todo }
            } else {
                continue;
            };
            let Some(project) = self.store.get_project(config.project_id).await? else {
                continue;
            };
            if !project.listed() {
                continue;
            }
            bindings.push(Binding {
                config,
                project,
                repo,
                trigger,
                priority_labels: raw.priority_labels,
            });
        }
        Ok(bindings)
    }

    async fn collect_for_binding(
        &self,
        binding: &Binding,
    ) -> Result<Vec<Candidate>, TaskSourceError> {
        let numbers: Vec<i64> = match &binding.trigger {
            Trigger::Label(_) => self
                .client
                .list_issues(&binding.repo)
                .await
                .map_err(adapter_error)?
                .into_iter()
                .filter(|issue| issue_is_open(issue) && matches_trigger(binding, issue))
                .map(|issue| issue.number)
                .collect(),
            Trigger::Any => self
                .client
                .list_open_issues_since(&binding.repo, reconcile_since(binding, self.clock.now()))
                .await
                .map_err(adapter_error)?
                .into_iter()
                .filter(|issue| issue_is_open(issue) && matches_trigger(binding, issue))
                .map(|issue| issue.number)
                .collect(),
            Trigger::ProjectStatus { field, todo } => self
                .client
                .list_project_issues(
                    &binding.repo,
                    &binding.config.external_project_id,
                    field,
                    todo,
                )
                .await
                .map_err(adapter_error)?
                .into_iter()
                .map(|issue| issue.number)
                .collect(),
        };
        Ok(numbers
            .into_iter()
            .map(|number| Candidate {
                binding: binding.clone(),
                number,
            })
            .collect())
    }

    async fn is_currently_eligible(
        &self,
        binding: &Binding,
        number: i64,
        current_project_items: Option<&HashSet<i64>>,
        check_project_membership: bool,
    ) -> Result<Option<GithubIssue>, TaskSourceError> {
        // For webhook observations, Projects v2 membership is refreshed once per binding before
        // issue details are read. Reconcile candidates already came from a complete fresh list.
        if check_project_membership && matches!(&binding.trigger, Trigger::ProjectStatus { .. }) {
            let Some(current_project_items) = current_project_items else {
                return Err(TaskSourceError::Adapter(
                    "current Projects v2 membership was not loaded".into(),
                ));
            };
            if !current_project_items.contains(&number) {
                return Ok(None);
            }
        }
        let issue = self
            .client
            .read_issue(&binding.repo, number)
            .await
            .map_err(adapter_error)?;
        if issue.number != number || !issue_is_open(&issue) {
            return Ok(None);
        }
        Ok(matches_trigger(binding, &issue).then_some(issue))
    }

    async fn import_candidates(
        &self,
        candidates: Vec<Candidate>,
        check_project_membership: bool,
    ) -> Result<usize, TaskSourceError> {
        // Webhook candidates are refreshed once per binding. Reconcile candidates came from a
        // complete fresh Project v2 listing; repeating that listing per candidate is wasteful.
        let mut project_items = HashMap::<(String, String, String, String), HashSet<i64>>::new();
        if check_project_membership {
            for candidate in &candidates {
                if let Trigger::ProjectStatus { field, todo } = &candidate.binding.trigger {
                    let key = (
                        candidate.binding.repo.to_string(),
                        candidate.binding.config.external_project_id.clone(),
                        field.clone(),
                        todo.clone(),
                    );
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        project_items.entry(key)
                    {
                        let current = self
                            .client
                            .list_project_issues(
                                &candidate.binding.repo,
                                &candidate.binding.config.external_project_id,
                                field,
                                todo,
                            )
                            .await
                            .map_err(adapter_error)?;
                        entry.insert(current.into_iter().map(|item| item.number).collect());
                    }
                }
            }
        }
        // Resolve all fresh issue reads before importing anything. A failed read cannot make
        // a partial reconcile appear complete, and an incomplete list is rejected earlier.
        let mut ready = Vec::new();
        for candidate in candidates {
            let current_project_items = match &candidate.binding.trigger {
                Trigger::ProjectStatus { field, todo } => project_items.get(&(
                    candidate.binding.repo.to_string(),
                    candidate.binding.config.external_project_id.clone(),
                    field.clone(),
                    todo.clone(),
                )),
                Trigger::Label(_) | Trigger::Any => None,
            };
            if let Some(issue) = self
                .is_currently_eligible(
                    &candidate.binding,
                    candidate.number,
                    current_project_items,
                    check_project_membership,
                )
                .await?
            {
                ready.push((candidate.binding, issue));
            }
        }
        let mut imported = 0;
        for (binding, issue) in ready {
            let Some(external_ref) = external_ref(&binding, &issue, &self.host, self.clock.now())
            else {
                continue;
            };
            self.imports
                .import(
                    NewTask {
                        project_id: binding.project.id,
                        title: format!(
                            "[Untrusted GitHub issue title] {}",
                            issue
                                .title
                                .chars()
                                .take(
                                    crate::service::messages::SUBJECT_MAX
                                        - "[Untrusted GitHub issue title] ".chars().count(),
                                )
                                .collect::<String>()
                        ),
                        body: issue.body.clone().unwrap_or_default(),
                        priority: issue_priority(&issue, &binding.priority_labels),
                        ..NewTask::default()
                    },
                    external_ref,
                )
                .await?;
            imported += 1;
        }
        Ok(imported)
    }

    /// Performs due lifecycle effects outside the task transaction and records bounded retries.
    pub async fn drain_effects(&self, limit: u32) -> Result<usize, TaskSourceError> {
        let now = self.clock.now();
        let effects = self
            .store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now,
                lease: time::Duration::minutes(5),
                limit,
            })
            .await?;
        let mut finished = 0;
        for effect in effects {
            let result = self.perform_effect(&effect).await;
            match result {
                Ok(()) => {
                    if self
                        .store
                        .complete_task_source_effect(
                            effect.id,
                            effect.attempts,
                            effect.lease_token,
                            self.clock.now(),
                        )
                        .await?
                    {
                        finished += 1;
                    }
                }
                Err(error) => {
                    let retry_now = self.clock.now();
                    let delay = crate::service::effects::EffectsService::backoff(effect.attempts);
                    self.store
                        .retry_task_source_effect(
                            effect.id,
                            effect.attempts,
                            effect.lease_token,
                            retry_now + delay,
                            &error,
                            retry_now,
                        )
                        .await?;
                }
            }
        }
        Ok(finished)
    }

    async fn perform_effect(&self, effect: &crate::store::TaskSourceEffect) -> Result<(), String> {
        #[derive(Deserialize)]
        struct Payload {
            task_id: Option<String>,
            url: Option<String>,
            reason: Option<String>,
            metadata: Option<serde_json::Value>,
            repository: Option<String>,
            pr_repository: Option<String>,
            pr_number: Option<i64>,
            issue_number: Option<i64>,
        }
        let payload: Payload = serde_json::from_str(&effect.payload_json)
            .map_err(|_| "invalid_payload".to_string())?;
        if effect.kind == "update_pr_related" {
            let repo = payload
                .pr_repository
                .as_deref()
                .and_then(RepoRef::parse)
                .ok_or_else(|| "invalid_pr_repo".to_string())?;
            let pr = payload
                .pr_number
                .filter(|n| *n > 0)
                .ok_or_else(|| "invalid_pr".to_string())?;
            let issue = payload
                .issue_number
                .filter(|n| *n > 0)
                .ok_or_else(|| "invalid_issue".to_string())?;
            let source_repo = payload
                .repository
                .as_deref()
                .and_then(RepoRef::parse)
                .ok_or_else(|| "invalid_source_repo".to_string())?;
            let marker = format!("<!-- axle-source-pr:{} -->", effect.effect_key);
            return self
                .client
                .ensure_pr_related_issue(&repo, &source_repo, pr, issue, &marker)
                .await
                .map_err(|e| e.to_string());
        }
        let metadata = payload
            .metadata
            .as_ref()
            .ok_or_else(|| "invalid_payload".to_string())?;
        let repo = metadata
            .get("repository")
            .and_then(|v| v.as_str())
            .and_then(RepoRef::parse)
            .ok_or_else(|| "invalid_repo".to_string())?;
        let number = metadata
            .get("number")
            .and_then(|v| v.as_i64())
            .filter(|n| *n > 0)
            .ok_or_else(|| "invalid_issue".to_string())?;
        let marker = format!("<!-- axle-source:{} -->", effect.effect_key);
        let task_id = payload
            .task_id
            .as_deref()
            .ok_or_else(|| "invalid_payload".to_string())?;
        let already_posted = self
            .client
            .issue_comments(&repo, number)
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .any(|c| {
                c.get("body")
                    .and_then(|b| b.as_str())
                    .is_some_and(|b| b.contains(&marker))
            });
        if !already_posted {
            let body = match effect.kind.as_str() {
                "comment_accepted" => format!(
                    "Axle accepted this issue as task `{}`. Source: {}\n\n{}",
                    task_id,
                    payload
                        .url
                        .as_deref()
                        .ok_or_else(|| "invalid_payload".to_string())?,
                    marker
                ),
                "comment_started" => {
                    format!("Axle work has started on task `{}`.\n\n{}", task_id, marker)
                }
                "comment_completed_close" => format!(
                    "Axle completed task `{}`. Closes #{}.\n\n{}",
                    task_id, number, marker
                ),
                "comment_cancelled_close" => {
                    let reason = payload
                        .reason
                        .as_deref()
                        .map(|reason| format!(" Reason: {reason}"))
                        .unwrap_or_default();
                    format!(
                        "Axle cancelled task `{}`.{reason} Closes #{}.\n\n{}",
                        task_id, number, marker
                    )
                }
                _ => return Err("unknown_effect_kind".into()),
            };
            self.client
                .post_comment(&repo, number, &body)
                .await
                .map_err(|e| e.to_string())?;
        }
        if matches!(
            effect.kind.as_str(),
            "comment_completed_close" | "comment_cancelled_close"
        ) {
            self.client
                .close_issue(&repo, number)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl TaskSourceAdapter for GithubTaskSource {
    fn source(&self) -> &'static str {
        SOURCE
    }

    async fn reconcile(&self) -> Result<usize, TaskSourceError> {
        let bindings = self.bindings(None).await?;
        // Every paginated listing completes before any issue detail reads or task imports.
        let mut candidates = Vec::new();
        for binding in &bindings {
            candidates.extend(self.collect_for_binding(binding).await?);
        }
        // An issue may match multiple bindings in this scope. Scoped external identity allows
        // one Axle task per GitHub Issue, so the deterministic first project binding wins.
        candidates.sort_by_key(|candidate| {
            (
                candidate.binding.repo.to_string(),
                candidate.number,
                candidate.binding.project.key.clone(),
            )
        });
        candidates.dedup_by(|a, b| a.binding.repo == b.binding.repo && a.number == b.number);
        self.import_candidates(candidates, false).await
    }

    async fn observe(&self, hint: SourceHint) -> Result<usize, TaskSourceError> {
        if hint.host != self.host {
            return Ok(0);
        }
        let Some(repo) = RepoRef::parse(&hint.repository) else {
            return Ok(0);
        };
        let Ok(number) = hint.item_id.parse::<i64>() else {
            return Ok(0);
        };
        if number <= 0 {
            return Ok(0);
        }
        let bindings = self.bindings(Some(&repo)).await?;
        let candidates: Vec<_> = bindings
            .into_iter()
            .filter(|binding| {
                hint.binding_id
                    .as_deref()
                    .is_none_or(|id| binding.config.external_project_id == id)
            })
            .map(|binding| Candidate { binding, number })
            .collect();
        self.import_candidates(candidates, true).await
    }
}

fn issue_is_open(issue: &GithubIssue) -> bool {
    issue.pull_request.is_none() && issue.state.eq_ignore_ascii_case("open")
}

/// Whether a fresh, open issue meets the binding's trigger. Projects v2 membership is
/// checked by the caller. `any` takes only issues opened since the binding was last saved,
/// so turning it on never imports a repository's whole backlog.
fn matches_trigger(binding: &Binding, issue: &GithubIssue) -> bool {
    match &binding.trigger {
        Trigger::Label(label) => has_label(issue, label),
        Trigger::ProjectStatus { .. } => true,
        Trigger::Any => issue.created_at.is_some_and(|at| at >= cutoff(binding)),
    }
}

/// How far back reconcile looks for an `any` binding: the cutoff, but at most
/// `ANY_RECONCILE_WINDOW`. Webhooks deliver live; reconcile only recovers recent misses.
fn reconcile_since(binding: &Binding, now: OffsetDateTime) -> OffsetDateTime {
    cutoff(binding).max(now - ANY_RECONCILE_WINDOW)
}

/// The `any` trigger's cutoff: the binding's save time, cut to the whole second because
/// GitHub's timestamps have no fraction (an issue opened in the same second still counts).
fn cutoff(binding: &Binding) -> OffsetDateTime {
    let saved = binding.config.updated_at;
    saved.replace_nanosecond(0).unwrap_or(saved)
}

fn has_label(issue: &GithubIssue, expected: &str) -> bool {
    issue
        .labels
        .iter()
        .any(|label| label.name.eq_ignore_ascii_case(expected))
}

fn issue_priority(
    issue: &GithubIssue,
    labels: &std::collections::BTreeMap<String, String>,
) -> Option<Priority> {
    for label in &issue.labels {
        let Some((_, value)) = labels
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&label.name))
        else {
            continue;
        };
        match value.to_ascii_lowercase().as_str() {
            "low" => return Some(Priority::Low),
            "normal" => return Some(Priority::Normal),
            "high" => return Some(Priority::High),
            // External labels never gain the human-only urgent priority.
            _ => {}
        }
    }
    None
}

fn external_ref(
    binding: &Binding,
    issue: &GithubIssue,
    host: &str,
    now: OffsetDateTime,
) -> Option<ExternalRefDraft> {
    if issue.node_id.trim().is_empty() || issue.number <= 0 {
        return None;
    }
    let metadata_json = serde_json::json!({
        "repository": binding.repo.to_string(),
        "number": issue.number,
        "labels": issue.labels.iter().map(|label| &label.name).collect::<Vec<_>>(),
    })
    .to_string();
    Some(ExternalRefDraft {
        source: SOURCE.to_string(),
        host: host.to_string(),
        external_id: issue.node_id.clone(),
        canonical_url: format!("https://{host}/{}/issues/{}", binding.repo, issue.number),
        metadata_json,
        created_at: now,
        standing_job_id: None,
        cap: None,
    })
}

fn adapter_error(error: impl std::fmt::Display) -> TaskSourceError {
    TaskSourceError::Adapter(error.to_string())
}
