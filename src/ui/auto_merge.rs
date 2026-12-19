//! Auto-merge on the task page: the "Why this did not auto-merge" panel (one row per PR, from
//! its newest `auto_merge` decision, which the page reads already) and each PR's Pause
//! auto-merge / Resume button. Shown only while `delivery.auto_merge` is not off for the
//! task's project.

use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::SessionCtx;
use super::views::{UiError, UiResult};
use crate::delivery::engine::decide::auto_merge::{PAUSE_MARK_RULE, pause_marked};
use crate::domain::{PrState, Task, TaskId};
use crate::http::AppState;
use crate::service::settings;
use crate::store::{ActionOutcome, DecisionKind, EngineAction, PrKey};

/// The panel: auto-merge's mode and a row per open GitHub PR of the task.
pub struct AutoMergePanel {
    /// `shadow` or `on`.
    pub mode: &'static str,
    pub rows: Vec<AutoMergeRow>,
}

/// One PR's auto-merge state. `text` can quote GitHub text (paths); askama escapes it.
pub struct AutoMergeRow {
    pub number: i64,
    pub repo: String,
    pub url: String,
    /// The state word, for the chip's class and the tests: `merged`, `queued`, `ready`,
    /// `would-merge`, `waiting`, `blocked`, `paused`, `failed` or `undecided`.
    pub state: &'static str,
    /// The state in words, on the chip.
    pub label: &'static str,
    /// The decision's reason (or what was done).
    pub text: String,
    /// `text` as the panel shows it, summarised when long.
    pub reason: super::reason::ReasonView,
    /// The high-risk paths and the globs they matched, when that is the reason.
    pub globs: Vec<String>,
    /// The PR carries a pause mark.
    pub paused: bool,
    pub approval: &'static str,
    pub approval_action: bool,
    pub approval_follow_up: Option<String>,
}

/// Strips the executor's "already done (…)" wrapper from a repeat of a finished action.
fn done_words(reason: &str) -> &str {
    reason
        .strip_prefix("already done (")
        .and_then(|r| r.strip_suffix(')'))
        .unwrap_or(reason)
}

/// The high-risk `path` matches `glob` pairs a gate reason names.
fn high_globs(text: &str) -> Vec<String> {
    let Some((_, rest)) = text.split_once("is high risk: ") else {
        return Vec::new();
    };
    rest.split(", ")
        .filter(|p| p.contains(" matches "))
        .map(str::to_string)
        .collect()
}

/// A PR's row from its newest `auto_merge` decision (`None`: not decided yet).
fn row_of(a: Option<&EngineAction>) -> (&'static str, &'static str, String) {
    let Some(a) = a else {
        return (
            "undecided",
            "Not decided yet",
            "The delivery engine has not decided on this PR yet.".into(),
        );
    };
    let kind = a.action_kind.as_deref();
    match (a.decision, kind) {
        // A merge, or the audit of one whose result arrived through an observation.
        (DecisionKind::Action, Some("merge_pr" | "merge_stack" | "record_auto_merge")) => {
            let words = done_words(&a.reason).to_string();
            // A send that finished without merging ("failed for good: …", "gave up …") is a
            // failure, whatever its outcome word.
            let failed_send = ["failed", "gave up", "attempt "]
                .iter()
                .any(|w| words.starts_with(w));
            let done = !failed_send
                && (a.outcome == ActionOutcome::Done
                    || (a.outcome == ActionOutcome::Skipped
                        && a.reason.starts_with("already done (")));
            if done && words.contains("merge queue") {
                ("queued", "Added to the merge queue", words)
            } else if done {
                ("merged", "Merged by auto-merge", words)
            } else if a.outcome == ActionOutcome::Failed || failed_send {
                ("failed", "Merge attempt failed", a.reason.clone())
            } else {
                ("ready", "Merging", a.reason.clone())
            }
        }
        (DecisionKind::Action, Some("note_auto_merge_blocked")) => {
            let reason = a
                .detail
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| a.reason.clone());
            ("blocked", "Waits", reason)
        }
        _ => {
            let r = a.reason.clone();
            if r.contains(": would merge ") {
                ("would-merge", "Would merge (shadow)", r)
            } else if r.starts_with("ready, waiting on #") || r.starts_with("ready, but not in") {
                ("waiting", "Ready, waiting", r)
            } else if r.starts_with("ready:") || r.contains("in the merge queue already") {
                ("ready", "Ready", r)
            } else if r.contains("paused") {
                ("paused", "Paused", r)
            } else {
                ("blocked", "Waits", r)
            }
        }
    }
}

/// The panel for `task`, from `actions` (the task's newest decision per PR and rule, which
/// the page reads anyway). One read of the task's PRs and one batched read of their pause
/// marks; `None` while auto-merge is off for the project.
pub async fn panel(
    state: &AppState,
    task: &Task,
    actions: &[EngineAction],
) -> UiResult<Option<AutoMergePanel>> {
    let effective = settings::effective_or_defaults(&*state.store, Some(task.project_id)).await;
    let mode = match effective.auto_merge() {
        "shadow" => "shadow",
        "on" => "on",
        _ => return Ok(None),
    };
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    let prs: Vec<_> = state
        .store
        .task_prs(&[task.id])
        .await?
        .into_iter()
        .filter(|p| p.number.is_some())
        .collect();
    let keys: Vec<PrKey> = prs
        .iter()
        .map(|p| PrKey {
            forge: "github".into(),
            host: host.clone(),
            repo_path: p.repo.clone(),
            number: p.number.unwrap_or_default(),
        })
        .collect();
    let mut marks = state
        .store
        .engine_marks_of_rule(PAUSE_MARK_RULE, &keys)
        .await?;
    marks.extend(
        state
            .store
            .engine_marks_of_rule(crate::delivery::engine::approval::APPROVAL_MARK_RULE, &keys)
            .await?,
    );
    let mut rows: Vec<AutoMergeRow> = prs
        .iter()
        .zip(&keys)
        .filter(|(p, _)| p.state == PrState::Open || p.state == PrState::Merged)
        .map(|(p, k)| {
            let decision = actions.iter().find(|a| {
                a.rule == "auto_merge"
                    && a.key.number == k.number
                    && a.key.repo_path.eq_ignore_ascii_case(&k.repo_path)
            });
            let (state, label, text) = row_of(decision);
            let own: Vec<_> = marks
                .iter()
                .filter(|m| {
                    m.key.number == k.number && m.key.repo_path.eq_ignore_ascii_case(&k.repo_path)
                })
                .cloned()
                .collect();
            let approval = crate::delivery::engine::approval::approval_of(&own);
            let approval_needed = decision
                .is_some_and(|_| crate::delivery::engine::approval::asks_approval(&text, k.number));
            AutoMergeRow {
                number: k.number,
                repo: p.repo.clone(),
                url: p.url.clone(),
                state,
                label,
                globs: high_globs(&text),
                reason: super::reason::ReasonView::of(text.as_str()),
                text,
                paused: pause_marked(&own),
                approval: if approval_needed && approval.is_some() {
                    "Approval needed again"
                } else if approval.is_some() {
                    "Approved"
                } else if approval_needed {
                    "Approval needed again"
                } else {
                    ""
                },
                approval_action: approval_needed,
                approval_follow_up: None,
            }
        })
        .collect();
    let growth = effective.approval_max_growth();
    for ((row, key), pr) in rows.iter_mut().zip(&keys).zip(&prs) {
        let own: Vec<_> = marks
            .iter()
            .filter(|m| {
                m.key.number == key.number && m.key.repo_path.eq_ignore_ascii_case(&key.repo_path)
            })
            .cloned()
            .collect();
        let Some(scope) = crate::delivery::engine::approval::approval_of(&own) else {
            continue;
        };
        let Some(stored) = state.store.pr_snapshot(key).await? else {
            continue;
        };
        let Ok(snapshot) = crate::delivery::engine::model::PrSnapshot::from_stored(&stored) else {
            continue;
        };
        if let crate::delivery::engine::approval::Judgement::Kept { follow_up: true } =
            crate::delivery::engine::approval::judge(
                &scope,
                &snapshot.change.files,
                snapshot.change.files_complete,
                growth,
            )
        {
            row.approval = "Approved, small follow-up push";
            row.approval_follow_up = Some(format!(
                "Approved {} changed lines; current PR has {} changed lines.",
                scope.lines,
                snapshot
                    .change
                    .files
                    .iter()
                    .map(|f| f.additions + f.deletions)
                    .sum::<i64>()
            ));
        }
        let _ = pr;
    }
    Ok(Some(AutoMergePanel { mode, rows }))
}

/// The risk tier auto-merge decided for a PR (`risk_tiers::classify`, its gate 6), as the
/// board's "Ready to merge" tag names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeRisk {
    /// A high-risk path: auto-merge leaves the merge to the owner.
    High,
    /// It cleared every gate, risk included: auto-merge takes it.
    Low,
    /// High risk with a current owner approval.
    Approved,
    /// High risk whose approval is absent or has lapsed.
    ApprovalNeededAgain,
}

impl MergeRisk {
    pub fn word(self) -> &'static str {
        match self {
            Self::High => "high risk",
            Self::Low => "low risk",
            Self::Approved => "high risk · approved",
            Self::ApprovalNeededAgain => "high risk · approval needed again",
        }
    }
}

/// The risk tier `a` (a PR's newest `auto_merge` decision) shows for the PR at `head`:
/// `High` when a high-risk gate stopped it (its own, or a PR's below it in the stack), `Low`
/// when it cleared every gate and auto-merge acts on it (a merge sent or about to be, or a
/// stacked PR that is ready). `None` for a decision at another head (a push since), one
/// that stopped at an earlier gate, so the tier was never reached, one at a later gate that
/// leaves the merge to the owner anyway (a release PR, no write credential), or a shadow
/// decision ("would merge", or a merge recorded while the rule is shadow-owned), which
/// sends nothing.
pub fn risk_of(a: &EngineAction, head: &str) -> Option<MergeRisk> {
    if a.rule != "auto_merge" || !a.head_sha.eq_ignore_ascii_case(head) {
        return None;
    }
    let (state, _, text) = row_of(Some(a));
    // A merge run's decision may add why it stops below a PR above this one ("; stops below
    // PR #9: PR #9 is high risk: …"): that is the higher PR's tier, not this one's.
    let own = text.split("; stops below PR #").next().unwrap_or_default();
    if own.contains(" is high risk: ") {
        return Some(MergeRisk::High);
    }
    // A shadow decision sends nothing: the owner still merges, so no tier is claimed.
    (a.mode == crate::store::ActionMode::Live && matches!(state, "merged" | "queued" | "ready"))
        .then_some(MergeRisk::Low)
}

/// The PRs a bottom PR's merge decision takes: `#8, #9` of "merge #8, #9 (up to #9) as one
/// GitHub stack", or `#8` and its followers of "merge PR #8; #9, #10 follow as each one
/// below lands". Empty for any other decision.
fn merge_run(text: &str) -> Vec<i64> {
    let own = text.split("; stops below PR #").next().unwrap_or_default();
    let list = |l: &str| -> Vec<i64> {
        l.split(", ")
            .filter_map(|n| n.trim().strip_prefix('#')?.parse().ok())
            .collect()
    };
    if let Some(rest) = own.strip_prefix("merge PR #") {
        let (first, follows) = rest.split_once("; ").unwrap_or((rest, ""));
        let mut run: Vec<i64> = first.parse().into_iter().collect();
        if let Some((l, _)) = follows.split_once(" follow") {
            run.extend(list(l));
        }
        run
    } else if let Some(rest) = own.strip_prefix("merge ") {
        rest.split_once(" (up to ")
            .map(|(l, _)| list(l))
            .unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// The PR a stacked PR's "ready" decision leaves the merge to: `N` of "ready: covered by PR
/// #N's decision, …" (the stack's bottom, which merges the run) or of "ready: merges once
/// PR #N lands …" (the PR below it). `None` for any other decision.
fn deciding_pr(reason: &str) -> Option<i64> {
    let rest = reason
        .strip_prefix("ready: covered by PR #")
        .or_else(|| reason.strip_prefix("ready: merges once PR #"))?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// How many deciding PRs `merge_risks` follows down a stack before it claims no tier.
const MAX_DECIDING_HOPS: usize = 8;

/// The risk tier of each stack's current PR (`store::current_pr`), by its URL, from the
/// newest `auto_merge` decision of every open PR of the stack (one read for every stack of a
/// board render). A stack merges together, so its tier is the stack's: `High` when any open
/// PR's decision is high risk (the owner merges that one), `Low` only when every open PR's
/// decision cleared the gates, `None` otherwise.
///
/// A stacked PR's "ready" decision leaves the merge to a PR below it ("covered by PR #N's
/// decision", where #N may be another task's PR, several tasks down): it is `Low` only when
/// #N's own newest decision, at #N's current head, is an actionable low-risk one (a merge
/// sent or about to be, which needs a write credential and live auto-merge), `High` when
/// #N's is high risk, and has no tier otherwise (no write credential, shadow, a push since,
/// #N not read). The PRs below come from each open PR's recorded parent (`stacked_on`):
/// those already among `stacks` cost nothing more, and the rest are read in one batch per
/// level down (their tasks' PRs, then their decisions), never per card. Only open PRs with
/// a number and a head are asked for.
pub async fn merge_risks<'a>(
    store: &dyn crate::store::Store,
    host: &str,
    stacks: impl IntoIterator<Item = &'a [crate::domain::TaskPr]>,
) -> crate::store::StoreResult<std::collections::HashMap<String, MergeRisk>> {
    use std::collections::{HashMap, HashSet};
    let key_at = |repo: &str, number: i64| PrKey {
        forge: "github".into(),
        host: host.to_string(),
        repo_path: repo.to_ascii_lowercase(),
        number,
    };
    // Each stack with an open current PR, and its open PRs with their keys and heads.
    type Judged<'s> = (
        &'s crate::domain::TaskPr,
        &'s [crate::domain::TaskPr],
        Vec<(PrKey, &'s str)>,
    );
    let judged: Vec<Judged<'_>> = stacks
        .into_iter()
        .filter_map(|stack| {
            let current = crate::store::current_pr(stack).filter(|p| p.state == PrState::Open)?;
            let open = stack
                .iter()
                .filter(|p| p.state == PrState::Open && p.merged_at.is_none())
                .map(|p| {
                    Some((
                        key_at(&p.repo, p.number?),
                        p.head_sha.as_deref().filter(|h| !h.is_empty())?,
                    ))
                })
                .collect::<Option<Vec<_>>>()?;
            Some((current, stack, open))
        })
        .collect();
    // Every open PR read so far: its head, and the PR (and task) it is stacked on.
    type Known = HashMap<
        PrKey,
        (
            String,
            Option<crate::domain::TaskId>,
            crate::domain::TaskId,
            crate::domain::ProjectId,
        ),
    >;
    let add = |known: &mut Known, p: &crate::domain::TaskPr| {
        if p.state != PrState::Open || p.merged_at.is_some() {
            return;
        }
        if let (Some(n), Some(head)) = (p.number, p.head_sha.as_deref())
            && !head.is_empty()
        {
            known.insert(
                key_at(&p.repo, n),
                (
                    head.to_string(),
                    p.stacked_on.map(|(t, _)| t),
                    p.task_id,
                    p.project_id,
                ),
            );
        }
    };
    let mut known = Known::new();
    let mut loaded: HashSet<crate::domain::TaskId> = HashSet::new();
    for (_, stack, _) in &judged {
        for p in *stack {
            loaded.insert(p.task_id);
            add(&mut known, p);
        }
    }
    // Read the decisions of every known PR, then the PRs of the tasks below them that are
    // not read yet, level by level: one batch per level, none past the stacks given when no
    // PR is stacked on another task's.
    let mut actions: Vec<EngineAction> = Vec::new();
    let mut asked: HashSet<PrKey> = HashSet::new();
    for _ in 0..=MAX_DECIDING_HOPS {
        let keys: Vec<PrKey> = known
            .keys()
            .filter(|k| !asked.contains(*k))
            .cloned()
            .collect();
        if !keys.is_empty() {
            actions.extend(
                store
                    .latest_engine_actions_of_rule("auto_merge", &keys)
                    .await?,
            );
            asked.extend(keys);
        }
        let below: Vec<crate::domain::TaskId> = known
            .values()
            .filter_map(|(_, t, _, _)| *t)
            .filter(|t| !loaded.contains(t))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if below.is_empty() {
            break;
        }
        for p in store.task_prs(&below).await? {
            add(&mut known, &p);
        }
        loaded.extend(below);
    }
    if actions.is_empty() {
        return Ok(HashMap::new());
    }
    let newest = |k: &PrKey| {
        actions.iter().find(|a| {
            a.key.number == k.number
                && a.key.forge == k.forge
                && a.key.host == k.host
                && a.key.repo_path.eq_ignore_ascii_case(&k.repo_path)
        })
    };
    // The tier of the PR `k` at `head`, following a stacked PR's "ready" decision down to the
    // PR that merges it, with the deciding PRs it passed (their pause marks count too).
    let risk = |k: &PrKey, head: &str| -> (Option<MergeRisk>, Vec<PrKey>) {
        let mut passed = Vec::new();
        let mut at = k.clone();
        let mut head = Some(head.to_string());
        for _ in 0..MAX_DECIDING_HOPS {
            // A deciding PR is judged at its current head: unknown, no tier.
            let Some(h) = head
                .take()
                .or_else(|| known.get(&at).map(|(h, _, _, _)| h.clone()))
            else {
                return (None, passed);
            };
            let Some(a) = newest(&at) else {
                return (None, passed);
            };
            let tier = risk_of(a, &h);
            if tier != Some(MergeRisk::Low) {
                return (tier, passed);
            }
            match deciding_pr(&a.reason) {
                // The PR that merges: its run must take the PR asked about and every PR
                // passed on the way down to it, or auto-merge does not take this one.
                None if passed.is_empty() => return (tier, passed),
                None => {
                    let run = merge_run(&row_of(Some(a)).2);
                    let covered = std::iter::once(k.number)
                        .chain(passed[..passed.len() - 1].iter().map(|p| p.number))
                        .all(|n| run.contains(&n));
                    return (tier.filter(|_| covered), passed);
                }
                Some(n) if n == at.number => return (None, passed),
                Some(n) => {
                    at = PrKey { number: n, ..at };
                    passed.push(at.clone());
                }
            }
        }
        (None, passed)
    };
    let tiers: Vec<(&crate::domain::TaskPr, Vec<PrKey>, MergeRisk)> = judged
        .iter()
        .filter_map(|(current, _, open)| {
            let mut keys: Vec<PrKey> = open.iter().map(|(k, _)| k.clone()).collect();
            let mut tiers = Vec::new();
            for (k, h) in open {
                let (tier, passed) = risk(k, h);
                tiers.push(tier);
                keys.extend(passed);
            }
            let tier = if tiers.contains(&Some(MergeRisk::High)) {
                MergeRisk::High
            } else if tiers.iter().all(|t| *t == Some(MergeRisk::Low)) {
                MergeRisk::Low
            } else {
                return None;
            };
            Some((*current, keys, tier))
        })
        .collect();
    // "Low risk" says auto-merge takes it: not while auto-merge is now off, in shadow or
    // paused for the project, nor while any open PR of the stack carries a pause mark (a
    // decision recorded before the change stands until the next pass), nor while it is so for
    // the project of any PR down the stack (a deciding PR may be another project's). The
    // settings are read once per project with a low tier to show, the pause marks in one
    // read.
    let low_keys: Vec<PrKey> = tiers
        .iter()
        .filter(|(_, _, t)| *t == MergeRisk::Low)
        .flat_map(|(_, keys, _)| keys.iter().cloned())
        .collect();
    let pauses = if low_keys.is_empty() {
        Vec::new()
    } else {
        store
            .engine_marks_of_rule(PAUSE_MARK_RULE, &low_keys)
            .await?
    };
    let paused = |k: &PrKey| {
        let own: Vec<_> = pauses
            .iter()
            .filter(|m| {
                m.key.number == k.number
                    && m.key.forge == k.forge
                    && m.key.host == k.host
                    && m.key.repo_path.eq_ignore_ascii_case(&k.repo_path)
            })
            .cloned()
            .collect();
        pause_marked(&own)
    };
    // The engine judges a PR by its task's project settings: the projects of the other
    // tasks whose PRs a low stack passes, in one read (none when no stack spans tasks).
    let other_tasks: Vec<crate::domain::TaskId> = tiers
        .iter()
        .filter(|(_, _, t)| *t == MergeRisk::Low)
        .flat_map(|(current, keys, _)| {
            keys.iter()
                .filter_map(|k| known.get(k).map(|(_, _, t, _)| *t))
                .filter(move |t| *t != current.task_id)
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let task_projects: HashMap<crate::domain::TaskId, crate::domain::ProjectId> =
        if other_tasks.is_empty() {
            HashMap::new()
        } else {
            store
                .get_tasks(&other_tasks)
                .await?
                .into_iter()
                .map(|t| (t.id, t.project_id))
                .collect()
        };
    let mut acting: std::collections::HashMap<crate::domain::ProjectId, bool> =
        std::collections::HashMap::new();
    let mut out = std::collections::HashMap::new();
    for (current, keys, tier) in tiers {
        let mut display_tier = tier;
        let max_growth = settings::effective_or_defaults(store, Some(current.project_id))
            .await
            .approval_max_growth();
        if tier == MergeRisk::High
            && let Some((key, head)) = judged
                .iter()
                .find(|(p, _, _)| p.url == current.url)
                .and_then(|(_, _, open)| {
                    open.iter()
                        .find(|(k, _)| k.number == current.number.unwrap_or_default())
                })
        {
            let gate_action = newest(key).is_some_and(|a| {
                crate::delivery::engine::approval::asks_approval(&a.reason, key.number)
            });
            if gate_action {
                let marks = store
                    .engine_marks_of_rule(
                        crate::delivery::engine::approval::APPROVAL_MARK_RULE,
                        std::slice::from_ref(key),
                    )
                    .await?;
                let scope = crate::delivery::engine::approval::approval_of(&marks);
                let kept = if let Some(scope) = scope {
                    match store.pr_snapshot(key).await? {
                        Some(s) => crate::delivery::engine::model::PrSnapshot::from_stored(&s)
                            .ok()
                            .is_some_and(|snap| {
                                matches!(
                                    crate::delivery::engine::approval::judge(
                                        &scope,
                                        &snap.change.files,
                                        snap.change.files_complete,
                                        max_growth
                                    ),
                                    crate::delivery::engine::approval::Judgement::Kept { .. }
                                )
                            }),
                        None => false,
                    }
                } else {
                    false
                };
                display_tier = if kept {
                    MergeRisk::Approved
                } else {
                    MergeRisk::ApprovalNeededAgain
                };
            }
            let _ = head;
        }
        if tier == MergeRisk::Low {
            if keys.iter().any(paused) {
                continue;
            }
            // The card's project, and for each PR down the stack its project and its task's
            // (a deciding PR may be another project's task's).
            let mut projects = vec![current.project_id];
            let mut on = true;
            for k in &keys {
                let Some((_, _, task, pr_project)) = known.get(k) else {
                    continue;
                };
                let task_project = if *task == current.task_id {
                    None
                } else if let Some(p) = task_projects.get(task) {
                    Some(*p)
                } else {
                    // A task not read: its settings are unknown, so no tier is claimed.
                    on = false;
                    None
                };
                for p in std::iter::once(*pr_project).chain(task_project) {
                    if !projects.contains(&p) {
                        projects.push(p);
                    }
                }
            }
            if on {
                for project in projects {
                    let acts = match acting.get(&project) {
                        Some(on) => *on,
                        None => {
                            let e = settings::effective_or_defaults(store, Some(project)).await;
                            let acts = e.auto_merge() == "on" && !e.auto_merge_paused();
                            acting.insert(project, acts);
                            acts
                        }
                    };
                    if !acts {
                        on = false;
                        break;
                    }
                }
            }
            if !on {
                continue;
            }
        }
        out.insert(current.url.clone(), display_tier);
    }
    Ok(out)
}

#[derive(Deserialize)]
pub struct PauseForm {
    pr: i64,
    #[serde(default)]
    repo: String,
    /// `true`: pause; anything else resumes.
    #[serde(default)]
    paused: String,
}

/// **Pause auto-merge** / **Resume** on one PR of the task (CSRF-checked POST).
pub async fn pause(
    State(state): State<AppState>,
    Extension(_session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<PauseForm>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let effective = settings::effective_or_defaults(&*state.store, Some(task.project_id)).await;
    if effective.auto_merge() == "off" {
        return Err(UiError::Invalid(
            "Auto-merge is off for this project (delivery.auto_merge).".into(),
        ));
    }
    let pr = state
        .store
        .task_prs(&[task.id])
        .await?
        .into_iter()
        .find(|p| p.number == Some(form.pr) && (form.repo.is_empty() || p.repo == form.repo))
        .ok_or(UiError::NotFound("No such PR on this task."))?;
    let key = PrKey {
        forge: "github".into(),
        host: crate::delivery::engine::github::github_host(&state.config.github.api_url),
        repo_path: pr.repo.clone(),
        number: form.pr,
    };
    state
        .delivery
        .set_auto_merge_paused(
            state.merger.as_deref(),
            &task,
            &pr,
            &key,
            form.paused == "true",
        )
        .await
        .map_err(|e| UiError::Internal(e.to_string()))?;
    // The engine reads the mark on its next pass; nudge it so the decision follows soon.
    if state.engine_handle.is_some()
        && let Some(repo) = crate::delivery::links::RepoRef::parse(&pr.repo)
    {
        let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
        state
            .bus
            .nudge_engine(&host, &repo, crate::store::WorkOrigin::Manual)
            .await?;
    }
    Ok(Redirect::to(&format!("/ui/tasks/{id}#auto-merge")).into_response())
}

#[derive(Deserialize)]
pub struct ApprovalForm {
    pr: i64,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    approved: String,
}

/// Records or withdraws an owner's one-time approval for a high-risk PR.
pub async fn approve(
    State(state): State<AppState>,
    Extension(_session): Extension<SessionCtx>,
    Path(id): Path<String>,
    Form(form): Form<ApprovalForm>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let pr = state
        .store
        .task_prs(&[task.id])
        .await?
        .into_iter()
        .find(|p| p.number == Some(form.pr) && (form.repo.is_empty() || p.repo == form.repo))
        .ok_or(UiError::NotFound("No such PR on this task."))?;
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    let key = PrKey {
        forge: "github".into(),
        host: host.clone(),
        repo_path: pr.repo.clone(),
        number: form.pr,
    };
    let approved = form.approved == "true";
    let detail = if approved {
        use crate::delivery::engine::model::PrSnapshot;
        let stored = state.store.pr_snapshot(&key).await?.ok_or_else(|| {
            UiError::Invalid("Axle has no current PR snapshot to approve.".into())
        })?;
        let snapshot = PrSnapshot::from_stored(&stored)
            .map_err(|_| UiError::Invalid("The PR snapshot cannot be read yet.".into()))?;
        if !snapshot.change.files_complete || !snapshot.change.files_listed {
            return Err(UiError::Invalid(
                "The PR file list is incomplete; refresh the PR before approving.".into(),
            ));
        }
        let paths = state
            .tasks
            .reservations(&task)
            .await
            .map_err(|e| UiError::Invalid(e.to_string()))?
            .declared;
        let scope = crate::delivery::engine::approval::Scope::new(
            &pr.head_sha.clone().unwrap_or_default(),
            &snapshot.change.files,
            true,
            paths,
        );
        serde_json::json!({"approved": true, "at": state.clock.now().format(&time::format_description::well_known::Rfc3339).unwrap_or_default(), "scope": scope})
    } else {
        serde_json::json!({"approved": false})
    };
    state
        .store
        .merge_engine_mark(&crate::store::EngineMarkWrite {
            key: &key,
            head_sha: crate::delivery::engine::approval::APPROVAL_MARK_HEAD,
            rule: crate::delivery::engine::approval::APPROVAL_MARK_RULE,
            detail: &detail,
            now: state.clock.now(),
        })
        .await?;
    if state.engine_handle.is_some()
        && let Some(repo) = crate::delivery::links::RepoRef::parse(&pr.repo)
    {
        state
            .bus
            .nudge_engine(&host, &repo, crate::store::WorkOrigin::Manual)
            .await?;
    }
    Ok(Redirect::to(&format!("/ui/tasks/{id}#auto-merge")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_risk_reasons_list_their_globs() {
        assert_eq!(
            high_globs(
                "PR #9 is high risk: `src/store/a.rs` matches `src/store/**`, `Cargo.toml` \
                 matches `Cargo.toml`"
            ),
            [
                "`src/store/a.rs` matches `src/store/**`",
                "`Cargo.toml` matches `Cargo.toml`"
            ]
        );
        assert!(high_globs("CI is failing on PR #9").is_empty());
        assert_eq!(
            done_words("already done (PR #9 merged by auto-merge)"),
            "PR #9 merged by auto-merge"
        );
    }

    fn decision(kind: Option<&str>, reason: &str, detail: serde_json::Value) -> EngineAction {
        let at = time::macros::datetime!(2026-12-09 12:00 UTC);
        EngineAction {
            id: uuid::Uuid::nil(),
            key: PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 9,
            },
            head_sha: "aaaaaaaa1".into(),
            rule: "auto_merge".into(),
            task_id: None,
            decision: if kind.is_some() {
                DecisionKind::Action
            } else {
                DecisionKind::Skip
            },
            action_kind: kind.map(str::to_string),
            idempotency_key: None,
            reason: reason.into(),
            mode: crate::store::ActionMode::Live,
            outcome: if kind.is_some() {
                ActionOutcome::Pending
            } else {
                ActionOutcome::Skipped
            },
            error_class: None,
            credential: None,
            detail,
            first_seen_at: at,
            last_seen_at: at,
            seen_count: 1,
            finished_at: None,
            source: None,
        }
    }

    #[test]
    fn a_merge_decision_names_the_prs_it_takes() {
        assert_eq!(
            merge_run("merge #8, #9 (up to #9) as one GitHub stack"),
            [8, 9]
        );
        assert_eq!(
            merge_run(
                "merge #8, #9 (up to #9) as one GitHub stack; stops below PR #10: PR #10 is \
                 high risk: `a` matches `a`"
            ),
            [8, 9]
        );
        assert_eq!(merge_run("merge PR #8"), [8]);
        assert_eq!(
            merge_run("merge PR #8; #9, #10 follow as each one below lands"),
            [8, 9, 10]
        );
        assert!(merge_run("PR #8 is in the merge queue already").is_empty());
        assert!(merge_run("ready: covered by PR #8's decision, which merges").is_empty());
    }

    #[test]
    fn a_shadow_merge_claims_no_tier() {
        let mut merge = decision(Some("merge_pr"), "merge PR #9", serde_json::Value::Null);
        assert_eq!(risk_of(&merge, "aaaaaaaa1"), Some(MergeRisk::Low));
        merge.mode = crate::store::ActionMode::Shadow;
        assert_eq!(risk_of(&merge, "aaaaaaaa1"), None);
    }

    #[test]
    fn a_stacked_ready_decision_names_the_pr_that_decides_it() {
        assert_eq!(
            deciding_pr("ready: covered by PR #8's decision, which merges the stack up to here"),
            Some(8)
        );
        assert_eq!(
            deciding_pr(
                "ready: merges once PR #12 lands and it is the bottom (its head and review stay)"
            ),
            Some(12)
        );
        assert_eq!(deciding_pr("merge PR #9"), None);
        assert_eq!(deciding_pr("ready, waiting on #8 (CI is failing)"), None);
    }

    #[test]
    fn the_risk_tier_comes_from_the_newest_decision_at_the_head() {
        let none = serde_json::Value::Null;
        let high = decision(
            Some("note_auto_merge_blocked"),
            "auto-merge waits: PR #9 is high risk: `src/a.rs` matches `src/**`",
            serde_json::json!({ "reason": "PR #9 is high risk: `src/a.rs` matches `src/**`" }),
        );
        assert_eq!(risk_of(&high, "aaaaaaaa1"), Some(MergeRisk::High));
        assert_eq!(risk_of(&high, "AAAAAAAA1"), Some(MergeRisk::High));
        // A push since: the decision is about another head.
        assert_eq!(risk_of(&high, "bbbbbbbb2"), None);
        // High because a PR below it is.
        let below = decision(
            None,
            "ready, waiting on #8 (PR #8 is high risk: `Cargo.toml` matches `Cargo.toml`)",
            none.clone(),
        );
        assert_eq!(risk_of(&below, "aaaaaaaa1"), Some(MergeRisk::High));
        // A run that stops below a high-risk PR above this one: this one is low risk.
        let above = decision(
            None,
            "shadow: would merge #9 (up to #9); nothing is sent in shadow; stops below PR \
             #10: PR #10 is high risk: `Cargo.toml` matches `Cargo.toml`",
            none.clone(),
        );
        // Shadow sends nothing: no tier is claimed, and the higher PR's is not this one's.
        assert_eq!(risk_of(&above, "aaaaaaaa1"), None);
        let merge = decision(
            Some("merge_pr"),
            "merge PR #9; stops below PR #10: PR #10 is high risk: `a` matches `a`",
            none.clone(),
        );
        assert_eq!(risk_of(&merge, "aaaaaaaa1"), Some(MergeRisk::Low));
        for low in [
            decision(Some("merge_pr"), "merge PR #9", none.clone()),
            decision(
                Some("merge_stack"),
                "merge #8, #9 (up to #9) as one GitHub stack",
                none.clone(),
            ),
            decision(
                None,
                "ready: covered by PR #8's decision, which merges the stack up to here",
                none.clone(),
            ),
        ] {
            assert_eq!(
                risk_of(&low, "aaaaaaaa1"),
                Some(MergeRisk::Low),
                "{}",
                low.reason
            );
        }
        // Stopped before the risk gate, or after it at a gate that leaves it to the owner.
        for unknown in [
            decision(None, "delivery.auto_merge is off", none.clone()),
            decision(
                Some("note_auto_merge_blocked"),
                "auto-merge waits: CI is failing on PR #9",
                serde_json::json!({ "reason": "CI is failing on PR #9" }),
            ),
            decision(
                None,
                "PR #9 is a release PR (delivery.auto_merge_release_prs is off)",
                none.clone(),
            ),
            decision(
                None,
                "would merge #9, but no write credential covers this repository",
                none.clone(),
            ),
        ] {
            assert_eq!(risk_of(&unknown, "aaaaaaaa1"), None, "{}", unknown.reason);
        }
        let mut failed = decision(Some("merge_pr"), "failed for good: 405", none);
        failed.outcome = ActionOutcome::Failed;
        assert_eq!(risk_of(&failed, "aaaaaaaa1"), None);
    }
}
