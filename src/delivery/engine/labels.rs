//! Deterministic labels for pull requests linked to Axle tasks.
//!
//! This module owns the classification rules. Keeping them pure makes shadow planning and
//! live reconciliation use exactly the same names.

use crate::delivery::github::capability::source_kind;
use crate::shared::github_capability::{Capability, CredentialKind, refused};
use std::collections::BTreeSet;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::decide::{Action, ActionKind, Decision, RuleContext, RuleId};
use super::model::PrSnapshot;
use super::registry::Rule;
use super::registry::{ActionHandler, ActionTarget, HandlerOutcome};
use crate::clock::Clock;
use crate::delivery::github::client::{GhError, GithubClient};
use crate::delivery::links::RepoRef;
use crate::store::EngineMark;
use crate::store::{EngineMarkWrite, Store};

/// Facts used to classify a linked pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelInputs<'a> {
    pub title: &'a str,
    pub commits: &'a [String],
    pub files: &'a [String],
    pub risk: &'a str,
    pub harness: Option<&'a str>,
    pub stacked: bool,
    /// Axle's auto-merge put the PR in the merge queue (or is merging it).
    pub auto_merged: bool,
    /// The PR left the merge queue without merging at least once.
    pub dequeued: bool,
}

/// The mark auto-merge writes on each PR of a run just before it merges or enqueues it
/// (head [`AUTO_MERGED_MARK_HEAD`], detail `{"requested_at": <RFC 3339>, "pending": bool}`): the
/// `auto-merged` label holds while the PR's queue entry is that request's.
pub const AUTO_MERGED_MARK_RULE: &str = "auto_merged_label";
pub const AUTO_MERGED_MARK_HEAD: &str = "any";

/// Set (true) on the mark while auto-merge's request is unanswered (GitHub still processing
/// an async merge, or its answer lost); auto-merge sets it false once the request merged,
/// queued, or was refused for certain. On every PR of the run, so a stack's lower PRs too.
pub const AUTO_MERGED_PENDING: &str = "pending";
/// The PR's head the request was for: [`AUTO_MERGED_PENDING`] holds only at that head.
pub const AUTO_MERGED_HEAD: &str = "head";
/// False on the mark from the request until GitHub merged or queued the PR (then true): an
/// unconfirmed request never plans the label, so a refused enqueue leaves none behind. A
/// mark without the field (written before it existed) keeps the older reading.
pub const AUTO_MERGED_CONFIRMED: &str = "confirmed";

fn latest_auto_merged(marks: &[EngineMark]) -> Option<&EngineMark> {
    marks
        .iter()
        .filter(|m| m.rule == AUTO_MERGED_MARK_RULE)
        .max_by_key(|m| m.created_at)
}

/// The request time on the PR's latest [`AUTO_MERGED_MARK_RULE`] mark, as written.
fn auto_merged_request(marks: &[EngineMark]) -> Option<&serde_json::Value> {
    latest_auto_merged(marks)?
        .detail
        .get(super::decide::auto_merge::REQUESTED_AT)
}

/// Whether the request on the PR's latest [`AUTO_MERGED_MARK_RULE`] mark is not confirmed
/// yet ([`AUTO_MERGED_CONFIRMED`] false): GitHub has not merged or queued it, so it holds no
/// label. A mark without the field is not.
fn auto_merged_unconfirmed(marks: &[EngineMark]) -> bool {
    latest_auto_merged(marks)
        .and_then(|m| m.detail.get(AUTO_MERGED_CONFIRMED))
        .and_then(|v| v.as_bool())
        == Some(false)
}

/// Whether `snapshot` is auto-merge's: its queue entry was made by the request on its
/// latest [`AUTO_MERGED_MARK_RULE`] mark, the snapshot was read before that request (so
/// it cannot show the entry yet), or the request is still unanswered
/// ([`AUTO_MERGED_PENDING`]). A PR out of the queue after it, a definite refusal, a request
/// GitHub has not confirmed ([`AUTO_MERGED_CONFIRMED`] false), or a PR queued by a human, is
/// not.
fn auto_merged(snapshot: &PrSnapshot, marks: &[EngineMark]) -> bool {
    let Some(mark) = latest_auto_merged(marks) else {
        return false;
    };
    let Some(request) = mark.detail.get(super::decide::auto_merge::REQUESTED_AT) else {
        return false;
    };
    if auto_merged_unconfirmed(marks) {
        return false;
    }
    let requested = request.as_str().and_then(|t| {
        time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
    });
    let pending = mark
        .detail
        .get(AUTO_MERGED_PENDING)
        .and_then(|v| v.as_bool())
        == Some(true)
        && mark
            .detail
            .get(AUTO_MERGED_HEAD)
            .and_then(|v| v.as_str())
            .is_some_and(|h| h.eq_ignore_ascii_case(&snapshot.change.head_sha));
    // Only a removal since the request ends it; an older one is another entry's.
    let dequeued_since = snapshot.dequeued().is_some_and(|removed| {
        requested.is_none_or(|r| removed.at >= r - super::decide::auto_merge::ENQUEUE_SKEW)
    });
    if pending && !dequeued_since {
        return true;
    }
    if requested.is_some_and(|r| snapshot.read_from() < r) {
        return true;
    }
    snapshot.queued().is_some_and(|entry| {
        let detail = serde_json::json!({ super::decide::auto_merge::REQUESTED_AT: request });
        super::decide::auto_merge::entry_of_request(&detail, entry.enqueued_at)
    })
}

/// The conventional type prefix and the managed labels it implies.
fn conventional_type(text: &str) -> Option<(&'static str, bool)> {
    let (prefix, _) = text.split_once(':')?;
    let prefix = prefix.trim();
    let breaking = prefix.ends_with('!');
    let prefix = prefix.trim_end_matches('!');
    let kind = prefix.split_once('(').map_or(prefix, |(kind, _)| kind);
    let label = match kind {
        "feat" | "feature" => "feature",
        "fix" | "bug" | "hotfix" => "bug",
        "perf" | "performance" => "performance",
        "refactor" => "refactor",
        "docs" | "doc" => "docs",
        "test" | "tests" => "tests",
        "chore" => "chore",
        "ci" => "ci",
        "build" => "build",
        _ => return None,
    };
    Some((label, breaking))
}

fn security_scope(text: &str) -> bool {
    let Some((head, _)) = text.split_once(':') else {
        return false;
    };
    head.split_once('(')
        .and_then(|(_, scope)| scope.strip_suffix(')'))
        .is_some_and(|scope| scope.split(',').any(|part| part.trim() == "security"))
}

fn security_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    ["auth", "credential", "secret", "seal", "token", "security"]
        .iter()
        .any(|part| {
            path.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|s| s.starts_with(part))
        })
}

fn dependency_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    matches!(
        name.as_str(),
        "cargo.toml"
            | "cargo.lock"
            | "package.json"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "bun.lock"
            | "bun.lockb"
            | "composer.json"
            | "composer.lock"
            | "go.mod"
            | "go.sum"
            | "pyproject.toml"
            | "poetry.lock"
            | "uv.lock"
            | "pipfile"
            | "pipfile.lock"
            | "gemfile"
            | "gemfile.lock"
            | "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "gradle.properties"
            | "libs.versions.toml"
            | "packages.lock.json"
            | "directory.packages.props"
            | "mix.exs"
            | "mix.lock"
            | "package.swift"
            | "package.resolved"
    ) || (name.starts_with("requirements") && name.ends_with(".txt"))
        || name.ends_with(".csproj")
        || name.ends_with(".fsproj")
        || name.ends_with(".vbproj")
}

/// Computes the desired Axle labels in stable order. A breaking label is additive to its
/// conventional type; security is also additive when a security scope or sensitive path is
/// present.
pub fn desired_labels(input: &LabelInputs<'_>) -> Vec<String> {
    let mut labels = BTreeSet::new();
    labels.insert("axle".to_string());

    let mut recognized = None;
    let mut breaking = false;
    for text in std::iter::once(input.title).chain(input.commits.iter().map(String::as_str)) {
        if let Some((kind, is_breaking)) = conventional_type(text) {
            if recognized.is_none() {
                recognized = Some(kind);
            }
            breaking |= is_breaking;
        }
    }
    if let Some(kind) = recognized {
        labels.insert(kind.to_string());
    }
    if breaking {
        labels.insert("breaking".to_string());
    }

    let text = std::iter::once(input.title)
        .chain(input.commits.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    let security_scope = text.lines().any(|line| {
        security_scope(line) || line.starts_with("security:") || line.starts_with("security(")
    });
    if security_scope || input.files.iter().any(|path| security_path(path)) {
        labels.insert("security".to_string());
    }
    if text.lines().any(|line| {
        line.starts_with("revert:")
            || line.starts_with("revert(")
            || line.starts_with("revert ")
            || line.starts_with("revert\"")
    }) {
        labels.insert("revert".to_string());
    }
    if input.title.to_ascii_lowercase().starts_with("release ")
        || input.title.to_ascii_lowercase().starts_with("release:")
        || input.title.to_ascii_lowercase().contains("release-plz")
    {
        labels.insert("release".to_string());
    }
    if input.title.to_ascii_lowercase().contains("[bot]")
        || text.lines().any(|line| {
            line.starts_with("chore(deps)")
                || line.starts_with("build(deps)")
                || line.starts_with("update dependency ")
        })
        || input.files.iter().any(|path| dependency_path(path))
    {
        labels.insert("dependencies".to_string());
    }

    if input.risk == "high" || input.risk == "low" {
        labels.insert(format!("risk:{}", input.risk));
    }
    if let Some(harness) = input.harness.filter(|name| !name.is_empty()) {
        labels.insert(format!("agent:{harness}"));
    }
    if input.stacked {
        labels.insert("stacked".to_string());
    }
    if input.auto_merged {
        labels.insert("auto-merged".to_string());
    }
    if input.dequeued {
        labels.insert("dequeued".to_string());
    }
    labels.into_iter().collect()
}

fn configured_name(names: &std::collections::BTreeMap<String, String>, label: &str) -> String {
    if let Some(name) = names.get(label) {
        return name.clone();
    }
    if let Some(harness) = label.strip_prefix("agent:")
        && let Some(name) = names.get("agent")
    {
        return format!("{name}:{harness}");
    }
    names
        .get(label)
        .cloned()
        .unwrap_or_else(|| label.to_string())
}

fn digest(labels: &[String]) -> String {
    Sha256::digest(labels.join("\n").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The built-in linked-PR label rule. Its last successful desired set is stored as an engine
/// mark, so unchanged observations make no Activity row and a later reversal can be applied.
pub struct PullRequestLabels;

impl Rule for PullRequestLabels {
    fn id(&self) -> &'static str {
        "pr_labels"
    }

    fn label(&self) -> &'static str {
        "Pull request labels"
    }

    fn decide(
        &self,
        snapshot: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext<'_>,
        _now: time::OffsetDateTime,
    ) -> Decision {
        let rule = RuleId("pr_labels");
        if ctx.task.is_none() || snapshot.change.state != super::model::CrState::Open {
            return Decision::skip(rule, "labels apply to open pull requests linked to a task");
        }
        // A history marker: once a pr_labels mark recorded it, it stays.
        let dequeued = snapshot.dequeued().is_some()
            || marks.iter().any(|mark| {
                mark.rule == "pr_labels"
                    && mark
                        .detail
                        .get("dequeued")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
            });
        let desired = desired_labels(&LabelInputs {
            auto_merged: auto_merged(snapshot, marks),
            dequeued,
            title: &snapshot.change.title,
            commits: &snapshot
                .change
                .commits
                .iter()
                .map(|commit| commit.message.clone())
                .collect::<Vec<_>>(),
            files: &snapshot
                .change
                .files
                .iter()
                .map(|f| f.path.clone())
                .collect::<Vec<_>>(),
            risk: &ctx.delivery.risk_tier,
            harness: ctx.delivery.harness.as_deref(),
            stacked: ctx.parents.iter().any(|parent| {
                parent.change.state == super::model::CrState::Open
                    && parent.change.source_branch == snapshot.change.target_branch
            }),
        })
        .into_iter()
        .map(|name| configured_name(&ctx.delivery.label_names, &name))
        .collect::<Vec<_>>();
        let latest_mark = marks
            .iter()
            .filter(|mark| mark.rule == "pr_labels")
            .max_by_key(|mark| mark.created_at);
        let latest_head_is_current = latest_mark.is_some_and(|mark| {
            mark.head_sha
                .eq_ignore_ascii_case(&snapshot.change.head_sha)
        });
        let latest = latest_mark
            .and_then(|mark| mark.detail.get("labels"))
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            });
        let from = latest
            .as_deref()
            .map(digest)
            .unwrap_or_else(|| "initial".to_string());
        let to = digest(&desired);
        let previous_key = latest_mark
            .and_then(|mark| mark.detail.get("action_key"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("initial");
        // Auto-merge adds its label on GitHub itself: a request the last reconciliation did
        // not account for reconciles again, so a failed merge's label comes off.
        let auto_request = auto_merged_request(marks).cloned().unwrap_or_default();
        let unchanged = latest_head_is_current
            && latest.as_ref() == Some(&desired)
            && latest_mark
                .and_then(|mark| mark.detail.get("auto_merged_request"))
                .cloned()
                .unwrap_or_default()
                == auto_request;
        let idempotency_key = if unchanged {
            previous_key.to_string()
        } else {
            let previous = Sha256::digest(previous_key.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            format!(
                "pr-labels:{}/{}#{}@{}:{from}:{to}:{previous}",
                snapshot.repo.host,
                snapshot.repo.path,
                snapshot.change.number,
                snapshot.change.head_sha
            )
        };
        let action = Action {
            rule,
            kind: ActionKind::Custom {
                kind: "axle.pr_labels".to_string(),
                payload: serde_json::json!({
                    "labels": desired,
                    "dequeued": dequeued,
                    "auto_merged_request": auto_request,
                    "auto_merged_name": configured_name(&ctx.delivery.label_names, "auto-merged"),
                }),
            },
            idempotency_key,
            reason: "reconcile Axle-managed pull-request labels".to_string(),
        };
        if unchanged {
            Decision::satisfied_replaying(rule, "the desired Axle labels are unchanged", action)
        } else {
            Decision::Act(action)
        }
    }
}

/// Performs a label reconciliation and records the desired set as the rule's last mark.
pub struct PullRequestLabelHandler {
    client: Arc<GithubClient>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
}

impl PullRequestLabelHandler {
    pub fn new(client: Arc<GithubClient>, store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            client,
            store,
            clock,
        }
    }
}

#[async_trait::async_trait]
impl ActionHandler for PullRequestLabelHandler {
    fn kind(&self) -> &str {
        "axle.pr_labels"
    }

    async fn execute(&self, action: &Action, target: &ActionTarget<'_>) -> HandlerOutcome {
        let Some(repo) = RepoRef::parse(&target.key.repo_path) else {
            return HandlerOutcome::Failed {
                class: "invalid_repo".into(),
                message: "the pull request repository path is invalid".into(),
            };
        };
        let labels: Vec<String> = match serde_json::from_value(
            action
                .kind
                .detail()
                .get("labels")
                .cloned()
                .unwrap_or_default(),
        ) {
            Ok(labels) => labels,
            Err(_) => {
                return HandlerOutcome::Failed {
                    class: "invalid_labels".into(),
                    message: "the engine's planned labels could not be read".into(),
                };
            }
        };
        // The pass decided before it acted: auto-merge may have added its label since (a
        // request after the decision, GitHub merged or queued it). Its mark is the truth, so
        // the label is kept; a request GitHub has not confirmed (refused, say) adds none.
        let planned = action.kind.detail();
        let marks = match self.store.engine_marks(target.key).await {
            Ok(marks) => marks,
            Err(error) => {
                return HandlerOutcome::Failed {
                    class: "store".into(),
                    message: error.to_string(),
                };
            }
        };
        let auto_request = auto_merged_request(&marks).cloned().unwrap_or_default();
        let mut labels = labels;
        if Some(&auto_request) != planned.get("auto_merged_request")
            && !auto_merged_unconfirmed(&marks)
            && let Some(name) = planned.get("auto_merged_name").and_then(|v| v.as_str())
            && !labels.iter().any(|l| l == name)
        {
            labels.push(name.to_string());
        }
        match self
            .client
            .reconcile_pr_labels(&repo, target.key.number, &labels)
            .await
        {
            Ok(changed) => {
                let dequeued =
                    planned.get("dequeued").and_then(serde_json::Value::as_bool) == Some(true);
                let detail = serde_json::json!({
                    "labels": labels,
                    "action_key": action.idempotency_key,
                    "dequeued": dequeued,
                    "auto_merged_request": auto_request,
                });
                let mark = EngineMarkWrite {
                    key: target.key,
                    head_sha: target.head_sha,
                    rule: "pr_labels",
                    detail: &detail,
                    now: self.clock.now(),
                };
                let stored = match self.store.put_engine_mark(&mark).await {
                    Ok(true) => Ok(()),
                    Ok(false) => self.store.update_engine_mark(&mark).await.map(|_| ()),
                    Err(error) => Err(error),
                };
                if let Err(error) = stored {
                    return HandlerOutcome::Failed {
                        class: "store".into(),
                        message: error.to_string(),
                    };
                }
                if changed {
                    HandlerOutcome::Done
                } else {
                    HandlerOutcome::Skipped {
                        reason: "Axle labels already match the desired set".into(),
                    }
                }
            }
            Err(GhError::NoToken) => HandlerOutcome::Failed {
                class: "no_write_credential".into(),
                message: "no write credential covers this repository".into(),
            },
            Err(GhError::Unexpected(403)) => {
                // Name the credential GitHub refused, not "the App" whatever it is.
                let source = self.client.write_source(&repo).await.ok().flatten();
                let kind = source.as_ref().map_or(CredentialKind::Token, source_kind);
                let who = source.map(|s| s.short()).unwrap_or_default();
                HandlerOutcome::Failed {
                    class: "missing_issues_write".into(),
                    message: format!(
                        "GitHub refused label management. {}",
                        refused(kind, &who, Capability::IssuesWrite, &repo.to_string())
                    ),
                }
            }
            Err(error) => HandlerOutcome::Failed {
                class: crate::delivery::engine::perform::gh_class(&error),
                message: error.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::decide::{tests::NOW, tests::ctx};
    use crate::delivery::engine::review::tests::snapshot;
    use crate::domain::TaskStatus;

    #[test]
    fn derives_type_security_risk_agent_and_stack_labels() {
        let input = LabelInputs {
            title: "feat(auth)!: rotate session token",
            commits: &[],
            files: &["src/service/auth.rs".to_string()],
            risk: "high",
            harness: Some("codex"),
            stacked: true,
            auto_merged: false,
            dequeued: false,
        };
        assert_eq!(
            desired_labels(&input),
            [
                "agent:codex",
                "axle",
                "breaking",
                "feature",
                "risk:high",
                "security",
                "stacked"
            ]
        );
    }

    #[test]
    fn falls_back_to_commit_type_and_marks_dependencies_and_reverts() {
        let input = LabelInputs {
            title: "Update dependency serde",
            commits: &[
                "revert: feat: add api".to_string(),
                "fix: repair".to_string(),
            ],
            files: &["Cargo.lock".to_string()],
            risk: "low",
            harness: None,
            stacked: false,
            auto_merged: false,
            dequeued: false,
        };
        let labels = desired_labels(&input);
        assert!(labels.contains(&"bug".to_string()));
        assert!(labels.contains(&"dependencies".to_string()));
        assert!(labels.contains(&"revert".to_string()));
        assert!(labels.contains(&"risk:low".to_string()));
    }

    #[test]
    fn open_pr_marks_make_a_reversed_label_transition_use_a_new_key() {
        let context = ctx(TaskStatus::Review);
        let rule = PullRequestLabels;
        let mut snapshot = snapshot("aaaaaaaa1");
        snapshot.change.title = "fix: update endpoint".into();

        let action_key = |decision: Decision| match decision {
            Decision::Act(action) => action.idempotency_key,
            other => panic!("expected label action, got {other:?}"),
        };
        let mark =
            |snapshot: &PrSnapshot, labels: Vec<String>, action_key: String, at| EngineMark {
                key: snapshot.key(),
                head_sha: snapshot.change.head_sha.clone(),
                rule: "pr_labels".into(),
                detail: serde_json::json!({"labels": labels, "action_key": action_key}),
                created_at: at,
            };

        let first_key = action_key(rule.decide(&snapshot, &[], &context, NOW));
        let first_labels = desired_labels(&LabelInputs {
            title: &snapshot.change.title,
            commits: &[],
            files: &[],
            risk: &context.delivery.risk_tier,
            harness: None,
            stacked: false,
            auto_merged: false,
            dequeued: false,
        });
        let first_mark = mark(&snapshot, first_labels, first_key.clone(), NOW);

        snapshot.change.title = "feat: update endpoint".into();
        let second_key =
            action_key(rule.decide(&snapshot, std::slice::from_ref(&first_mark), &context, NOW));
        let second_labels = desired_labels(&LabelInputs {
            title: &snapshot.change.title,
            commits: &[],
            files: &[],
            risk: &context.delivery.risk_tier,
            harness: None,
            stacked: false,
            auto_merged: false,
            dequeued: false,
        });
        let second_mark = mark(
            &snapshot,
            second_labels,
            second_key.clone(),
            NOW + time::Duration::seconds(1),
        );

        snapshot.change.title = "fix: update endpoint".into();
        let reversed_key = action_key(rule.decide(
            &snapshot,
            &[first_mark.clone(), second_mark.clone()],
            &context,
            NOW,
        ));
        assert_ne!(reversed_key, first_key);

        let third_mark = mark(
            &snapshot,
            desired_labels(&LabelInputs {
                title: &snapshot.change.title,
                commits: &[],
                files: &[],
                risk: &context.delivery.risk_tier,
                harness: None,
                stacked: false,
                auto_merged: false,
                dequeued: false,
            }),
            reversed_key,
            NOW + time::Duration::seconds(2),
        );
        snapshot.change.title = "feat: update endpoint".into();
        let second_cycle_key = action_key(rule.decide(
            &snapshot,
            &[first_mark, second_mark, third_mark],
            &context,
            NOW + time::Duration::seconds(3),
        ));
        assert_ne!(
            second_cycle_key, second_key,
            "returning to the same transition must not reuse its send-ledger key"
        );
    }

    #[test]
    fn label_marks_are_idempotent_on_the_same_head_and_reconcile_on_a_new_head() {
        let context = ctx(TaskStatus::Review);
        let rule = PullRequestLabels;
        let mut snapshot = snapshot("aaaaaaaa1");
        snapshot.change.title = "fix: update endpoint".into();
        let desired = desired_labels(&LabelInputs {
            title: &snapshot.change.title,
            commits: &[],
            files: &[],
            risk: &context.delivery.risk_tier,
            harness: None,
            stacked: false,
            auto_merged: false,
            dequeued: false,
        });
        let mark = EngineMark {
            key: snapshot.key(),
            head_sha: snapshot.change.head_sha.clone(),
            rule: "pr_labels".into(),
            detail: serde_json::json!({"labels": desired, "action_key": "previous-action"}),
            created_at: NOW,
        };

        let same_head = rule.decide(
            &snapshot,
            std::slice::from_ref(&mark),
            &context,
            NOW + time::Duration::seconds(1),
        );
        assert!(
            matches!(same_head, Decision::Satisfied { .. }),
            "{same_head:?}"
        );

        snapshot.change.head_sha = "bbbbbbbb2".into();
        let new_head = rule.decide(
            &snapshot,
            &[mark],
            &context,
            NOW + time::Duration::seconds(2),
        );
        let Decision::Act(action) = new_head else {
            panic!("a new PR head must reconcile labels, got {new_head:?}");
        };
        assert_ne!(action.idempotency_key, "previous-action");
        assert!(action.idempotency_key.contains("@bbbbbbbb2:"));
    }
}
