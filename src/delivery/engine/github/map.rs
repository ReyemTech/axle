//! GitHub's words onto the neutral model.

use std::collections::HashSet;

use globset::GlobBuilder;
use time::OffsetDateTime;

use super::query::{GqlActor, GqlComment, GqlPr, GqlProtection, GqlRollup, GqlThread, Named};
use crate::delivery::engine::merge_queue::{MergeQueueView, QueueEntry, QueueRemoval, QueueState};
use crate::delivery::engine::model::{
    Access, BODY_MAX, COMMENT_BODY_MAX, ChangeRequest, ChangedFile, Check, CheckRollup, CheckState,
    Checks, Comment, Commit, Conversation, CrState, ForgeRepo, MainView, MergeMethod, MergeState,
    Person, PrSnapshot, Review, Reviews, Thread, Threads, Verdict,
};

/// Lines past the cut kept for their revert marks, and the characters kept of each.
const KEPT_MARK_LINES: usize = 8;
const MARK_LINE_MAX: usize = 200;

/// A description cut at `BODY_MAX` characters, followed by the lines after the cut that
/// hold a revert mark (`This reverts commit`, `Reverts`) or a fix reference (`Fixes #N`,
/// `Follow-up to #N`), so a long description still links the merge it reverts or fixes
/// (`delivery::followups::revert_marks`).
pub(crate) fn clip_body(body: &str) -> String {
    let Some((cut, _)) = body.char_indices().nth(BODY_MAX) else {
        return body.to_string();
    };
    let mut out = body[..cut].to_string();
    for line in body[cut..]
        .lines()
        .filter(|l| {
            l.contains("This reverts commit ")
                || l.contains("Reverts ")
                || crate::delivery::followups::has_ref_mark(l)
        })
        .take(KEPT_MARK_LINES)
    {
        out.push('\n');
        out.extend(line.trim().chars().take(MARK_LINE_MAX));
    }
    out
}

fn parse_time(s: Option<&str>) -> Option<OffsetDateTime> {
    s.and_then(|s| OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok())
}

fn person(a: &GqlActor) -> Person {
    Person {
        login: a.login.clone(),
        bot: a.typename == "Bot",
    }
}

fn comment(c: &GqlComment) -> Option<Comment> {
    Some(Comment {
        id: c.id.clone(),
        author: c.author.as_ref().map(person),
        body: c.body.chars().take(COMMENT_BODY_MAX).collect(),
        created_at: parse_time(c.created_at.as_deref())?,
        url: c.url.clone(),
        reply: None,
    })
}

/// A thread's latest page of comments (`latest`, oldest first) without its first comment.
fn replies(t: &GqlThread) -> Vec<Comment> {
    let first = t.comments.items().next().map(|f| &f.id);
    t.latest
        .items()
        .filter(|c| Some(&c.id) != first)
        .filter_map(|c| {
            // Verdicts and Axle's attribution are read before the body is cut.
            let mut reply = comment(c)?;
            reply.reply = Some(crate::delivery::engine::review::read_reply_marks(&c.body));
            Some(reply)
        })
        .collect()
}

pub(crate) fn access(word: Option<&str>) -> Access {
    match word {
        Some("OWNER") => Access::Owner,
        Some("MEMBER") => Access::Member,
        Some("COLLABORATOR") => Access::Collaborator,
        Some("CONTRIBUTOR") => Access::Contributor,
        Some("NONE" | "FIRST_TIMER" | "FIRST_TIME_CONTRIBUTOR") => Access::None,
        _ => Access::Unknown,
    }
}

/// Check names the base branch's protection rule requires; none without a rule.
fn required_names(pr: &GqlPr) -> HashSet<&str> {
    protection_names(
        pr.base_ref
            .as_ref()
            .and_then(|b| b.branch_protection_rule.as_ref()),
    )
}

/// Check names a protection rule requires; none without a rule.
fn protection_names(rule: Option<&GqlProtection>) -> HashSet<&str> {
    let Some(rule) = rule else {
        return HashSet::new();
    };
    rule.required_status_check_contexts
        .iter()
        .map(String::as_str)
        .chain(
            rule.required_status_checks
                .iter()
                .map(|c| c.context.as_str()),
        )
        .collect()
}

fn ref_patterns_match(patterns: &[String], ref_name: &str) -> Result<bool, ()> {
    let mut unknown = false;
    for pattern in patterns {
        if matches!(pattern.as_str(), "~ALL" | "~DEFAULT_BRANCH") {
            return Ok(true);
        }
        match GlobBuilder::new(pattern).literal_separator(true).build() {
            Ok(glob) if glob.compile_matcher().is_match(ref_name) => return Ok(true),
            Ok(_) => {}
            Err(_) => unknown = true,
        }
    }
    if unknown { Err(()) } else { Ok(false) }
}

/// Whether an active branch ruleset applies to the default branch. `None` means the
/// conditions could not be read or matched, so callers must treat the required-check list
/// as incomplete instead of treating main as green.
fn ruleset_applies(ruleset: &super::query::GqlRuleset, branch: &str) -> Option<bool> {
    let condition = ruleset.conditions.ref_name.as_ref()?;
    if condition.include.is_empty() {
        return None;
    }
    let ref_name = format!("refs/heads/{branch}");
    let included = ref_patterns_match(&condition.include, &ref_name).ok()?;
    if !included {
        return Some(false);
    }
    let excluded = ref_patterns_match(&condition.exclude, &ref_name).ok()?;
    Some(!excluded)
}

/// Required checks from the branch protection rule and all active rulesets matching the
/// default branch. The completeness flag prevents a partial ruleset read from looking green.
fn main_required_names(
    r: &Named,
    rulesets: Option<&super::query::Conn<super::query::GqlRuleset>>,
) -> (HashSet<String>, bool) {
    let mut names: HashSet<String> = protection_names(r.branch_protection_rule.as_ref())
        .into_iter()
        .map(str::to_string)
        .collect();
    let Some(rulesets) = rulesets else {
        return (names, false);
    };
    let mut complete = rulesets.is_complete();
    for ruleset in rulesets.items() {
        if ruleset.enforcement != "ACTIVE" {
            continue;
        }
        match ruleset_applies(ruleset, &r.name) {
            Some(true) => {}
            Some(false) => continue,
            None => {
                complete = false;
                continue;
            }
        }
        let Some(rules) = ruleset.rules.as_ref() else {
            complete = false;
            continue;
        };
        complete &= rules.is_complete();
        for rule in rules.items() {
            let Some(parameters) = rule.parameters.as_ref() else {
                complete = false;
                continue;
            };
            names.extend(
                parameters
                    .required_status_checks
                    .iter()
                    .map(|check| check.context.clone()),
            );
        }
    }
    (names, complete)
}

fn checks(pr: &GqlPr) -> Checks {
    let rollup_node = pr
        .latest_head_check
        .items()
        .next()
        .and_then(|n| n.commit.status_check_rollup.as_ref());
    rollup_checks(rollup_node, &required_names(pr))
}

/// A commit's status rollup as checks, `required` naming the required ones.
fn rollup_checks(rollup_node: Option<&GqlRollup>, required: &HashSet<&str>) -> Checks {
    let Some(r) = rollup_node else {
        return Checks {
            rollup: CheckRollup::None,
            items: Vec::new(),
            complete: true,
        };
    };
    let items = r
        .contexts
        .nodes
        .iter()
        .flatten()
        .map(|c| {
            if c.typename == "StatusContext" {
                Check {
                    name: c.context.clone().unwrap_or_default(),
                    source: None,
                    state: check_state(None, c.state.as_deref()),
                    required: required.contains(c.context.as_deref().unwrap_or_default()),
                    url: c.target_url.clone(),
                }
            } else {
                Check {
                    name: c.name.clone().unwrap_or_default(),
                    source: c
                        .check_suite
                        .as_ref()
                        .and_then(|s| s.app.as_ref())
                        .and_then(|a| a.slug.clone()),
                    state: check_state(c.status.as_deref(), c.conclusion.as_deref()),
                    required: required.contains(c.name.as_deref().unwrap_or_default()),
                    url: c.details_url.clone(),
                }
            }
        })
        .collect();
    Checks {
        rollup: rollup(r.state.as_deref()),
        items,
        complete: !r.contexts.page_info.has_next_page,
    }
}

/// The default branch's head and its checks from the repository's `defaultBranchRef`
/// (`main_ref!`); `None` when the ref did not name a commit.
pub(crate) fn main_view(
    r: &Named,
    rulesets: Option<&super::query::Conn<super::query::GqlRuleset>>,
) -> Option<MainView> {
    let commit = r.target.as_ref().filter(|c| !c.oid.is_empty())?;
    let (required, rulesets_complete) = main_required_names(r, rulesets);
    let required_refs: HashSet<&str> = required.iter().map(String::as_str).collect();
    let mut checks = rollup_checks(commit.status_check_rollup.as_ref(), &required_refs);
    checks.complete &= rulesets_complete;
    let mut names: Vec<String> = required.into_iter().collect();
    names.sort();
    Some(MainView {
        branch: r.name.clone(),
        sha: commit.oid.clone(),
        checks,
        required: names,
    })
}

pub(crate) fn to_snapshot(
    repo: &ForgeRepo,
    pr: &GqlPr,
    default_branch: Option<&str>,
    patch_hash: Option<String>,
    taken_at: OffsetDateTime,
    label: &str,
) -> PrSnapshot {
    let state = match pr.state.as_str() {
        "MERGED" => CrState::Merged,
        "CLOSED" => CrState::Closed,
        _ => CrState::Open,
    };
    let merge_method = match (state, &pr.merge_commit) {
        (CrState::Merged, Some(mc)) => match mc.parents.as_ref().map(|p| p.total_count) {
            Some(n) if n >= 2 => Some(MergeMethod::MergeCommit),
            Some(1) => Some(MergeMethod::Linear),
            _ => None,
        },
        _ => None,
    };
    let change = ChangeRequest {
        number: pr.number,
        state,
        draft: pr.is_draft,
        title: pr.title.clone(),
        body: pr.body.as_deref().map(clip_body),
        author: pr.author.as_ref().map(person),
        source_branch: pr.head_ref_name.clone(),
        cross_repository: pr.is_cross_repository,
        target_branch: pr.base_ref_name.clone(),
        default_branch: default_branch.map(str::to_string),
        head_sha: pr.head_ref_oid.clone(),
        base_sha: pr.base_ref_oid.clone(),
        mergeable: match pr.mergeable.as_deref() {
            Some("MERGEABLE") => Some(true),
            Some("CONFLICTING") => Some(false),
            _ => None,
        },
        merge_state: merge_state(pr.merge_state_status.as_deref().unwrap_or("UNKNOWN")),
        commits: pr
            .commits
            .items()
            .map(|n| Commit {
                sha: n.commit.oid.clone(),
                message: n.commit.message_headline.clone(),
                authors: n
                    .commit
                    .authors
                    .items()
                    .filter_map(|a| a.user.as_ref().map(|u| u.login.clone()))
                    .collect(),
            })
            .collect(),
        commits_complete: pr.commits.is_complete(),
        files: pr
            .files
            .items()
            .map(|f| ChangedFile {
                path: f.path.clone(),
                additions: f.additions,
                deletions: f.deletions,
                change: f.change_type.as_deref().unwrap_or_default().to_lowercase(),
                previous_path: None,
            })
            .collect(),
        files_complete: pr.files.is_complete(),
        files_listed: false,
        hunks: None,
        merge_hunks: None,
        merge_base_hunks: None,
        patch_hash,
        patch_failed_at: None,
        merge_commit_sha: pr.merge_commit.as_ref().map(|m| m.oid.clone()),
        merged_at: parse_time(pr.merged_at.as_deref()),
        merge_method,
        opened_at: parse_time(pr.created_at.as_deref()),
        ready_at: pr
            .ready_events
            .items()
            .filter_map(|e| parse_time(e.created_at.as_deref()))
            .max(),

        updated_at: parse_time(pr.updated_at.as_deref()),
    };
    let reviews = Reviews {
        items: pr
            .reviews
            .items()
            .filter_map(|r| {
                let verdict = match r.state.as_str() {
                    "APPROVED" => Verdict::Approved,
                    "CHANGES_REQUESTED" => Verdict::ChangesRequested,
                    "COMMENTED" => Verdict::Commented,
                    "DISMISSED" => Verdict::Dismissed,
                    _ => return None,
                };
                Some(Review {
                    id: r.id.clone(),
                    reviewer: r.author.as_ref().map_or_else(
                        || Person {
                            login: crate::delivery::engine::model::GHOST_LOGIN.into(),
                            bot: false,
                        },
                        person,
                    ),
                    access: if r.author.is_some() {
                        access(r.author_association.as_deref())
                    } else {
                        Access::Unknown
                    },
                    verdict,
                    head_sha: r.commit.as_ref().map(|c| c.oid.clone()),
                    submitted_at: parse_time(r.submitted_at.as_deref()),
                    comments: r.comments.as_ref().map(|c| c.total_count),
                })
            })
            .collect(),
        complete: pr.reviews.is_complete(),
    };
    let threads = Threads {
        items: pr
            .review_threads
            .items()
            .map(|t| (t, replies(t)))
            .map(|(t, replies)| Thread {
                resolved: t.is_resolved,
                outdated: t.is_outdated,
                path: t.path.clone(),
                line: t.line,
                side: t.diff_side.clone(),
                first: t.comments.items().next().and_then(comment),
                number: t.comments.items().next().and_then(|c| c.database_id),
                repliers: t
                    .repliers
                    .items()
                    .skip(1)
                    .filter_map(|r| r.author.as_ref().map(|a| a.login.clone()))
                    .collect(),
                last: replies.last().cloned(),
                replies,
            })
            .collect(),
        complete: pr.review_threads.is_complete(),
    };
    let comments: Vec<Comment> = pr.comments.items().filter_map(comment).collect();
    let dropped = comments.len() < pr.comments.items().count();
    let conversation = Conversation {
        comments,
        complete: pr.comments.is_complete() && !dropped,
    };
    PrSnapshot {
        fresh: Default::default(),
        stale: Default::default(),
        patches: Vec::new(),
        patched_at: None,
        repo: repo.clone(),
        change,
        checks: checks(pr),
        reviews,
        threads,
        conversation,
        taken_at,
        read_started_at: None,
        observed_with: label.to_string(),
        delivery: None,
        landing: None,
        extra: Default::default(),
        extra_errors: Default::default(),
        merge_queue: queue_view(pr),
        main: None,
        stack: None,
    }
}

/// Characters kept of a dequeue reason.
const QUEUE_REASON_MAX: usize = 200;

/// The merge-queue view of `pr`: `None` when the query did not ask for it (the plain
/// queries, see `query::QUEUE_FIELD_WORDS`). The latest queue event is a removal only when
/// no addition came after it (`timelineItems(last: 1)` over both kinds).
pub(crate) fn queue_view(pr: &GqlPr) -> Option<MergeQueueView> {
    let events = pr.queue_events.as_ref()?;
    let entry = pr.merge_queue_entry.as_ref().map(|e| QueueEntry {
        state: match e.state.as_deref() {
            Some("QUEUED") => QueueState::Queued,
            Some("AWAITING_CHECKS") => QueueState::AwaitingChecks,
            Some("MERGEABLE") => QueueState::Mergeable,
            Some("UNMERGEABLE") => QueueState::Unmergeable,
            Some("LOCKED") => QueueState::Locked,
            _ => QueueState::Unknown,
        },
        position: e.position,
        enqueued_at: parse_time(e.enqueued_at.as_deref()),
    });
    // The latest removal, force push or commit: this removal (no push since, so the head is
    // the one removed), a push (the removal no longer applies), or not read.
    let last_push = pr.last_push.as_ref().and_then(|c| c.items().last());
    let removed = events
        .items()
        .last()
        .filter(|e| e.typename == "RemovedFromMergeQueueEvent" && !e.id.is_empty())
        .filter(|e| last_push.is_none_or(|p| p.typename == e.typename))
        .and_then(|e| {
            let unpushed = last_push.is_some_and(|p| p.id == e.id);
            Some(QueueRemoval {
                id: e.id.clone(),
                at: parse_time(e.created_at.as_deref())?,
                reason: e
                    .reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .map(|r| r.chars().take(QUEUE_REASON_MAX).collect()),
                head_sha: Some(pr.head_ref_oid.clone()).filter(|h| unpushed && !h.is_empty()),
                group_sha: e
                    .before_commit
                    .as_ref()
                    .map(|c| c.oid.clone())
                    .filter(|o| !o.is_empty()),
                failed_jobs: vec![],
                failed_test: None,
                run_url: None,
            })
        });
    Some(MergeQueueView { entry, removed })
}

pub(crate) fn merge_state(word: &str) -> MergeState {
    match word {
        "CLEAN" | "HAS_HOOKS" => MergeState::Clean,
        "BEHIND" => MergeState::Behind,
        "DIRTY" => MergeState::Conflict,
        "BLOCKED" | "DRAFT" => MergeState::Blocked,
        "UNSTABLE" => MergeState::Unstable,
        _ => MergeState::Unknown,
    }
}

/// A check run's `status` and `conclusion`, or a status context (no status) and its `state`.
pub(crate) fn check_state(status: Option<&str>, conclusion_or_state: Option<&str>) -> CheckState {
    if status.is_some_and(|s| s != "COMPLETED") {
        return CheckState::Pending;
    }
    match conclusion_or_state {
        Some("SUCCESS") => CheckState::Passing,
        Some("NEUTRAL") => CheckState::Neutral,
        Some("SKIPPED") => CheckState::Skipped,
        Some(
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
            | "STALE",
        ) => CheckState::Failing,
        _ => CheckState::Pending,
    }
}

pub(crate) fn rollup(word: Option<&str>) -> CheckRollup {
    match word {
        Some("SUCCESS") => CheckRollup::Passing,
        Some("PENDING" | "EXPECTED") => CheckRollup::Pending,
        Some("FAILURE" | "ERROR") => CheckRollup::Failing,
        _ => CheckRollup::None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::model::ForgeKind;

    fn repo() -> ForgeRepo {
        ForgeRepo {
            forge: ForgeKind::Github,
            host: "github.com".into(),
            path: "acme/web".into(),
        }
    }

    fn pr(extra: serde_json::Value) -> GqlPr {
        let mut v = json!({
            "number": 7, "title": "t", "state": "OPEN", "isDraft": false,
            "author": {"__typename": "User", "login": "octo"},
            "headRefName": "feat", "headRefOid": "aaa", "baseRefName": "main", "baseRefOid": "bbb",
            "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN"
        });
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    fn snap(p: &GqlPr) -> PrSnapshot {
        to_snapshot(
            &repo(),
            p,
            Some("main"),
            None,
            datetime!(2026-12-09 12:00 UTC),
            "lbl",
        )
    }

    #[test]
    fn cross_repository_is_kept() {
        assert_eq!(snap(&pr(json!({}))).change.cross_repository, None);
        for fork in [true, false] {
            let s = snap(&pr(json!({ "isCrossRepository": fork })));
            assert_eq!(s.change.cross_repository, Some(fork));
        }
        // Stored and read back: an older snapshot without the field reads as unknown.
        let s = snap(&pr(json!({ "isCrossRepository": true })));
        let back: PrSnapshot = serde_json::from_value(s.to_json()).unwrap();
        assert_eq!(back.change.cross_repository, Some(true));
        let mut old = snap(&pr(json!({}))).to_json();
        assert!(old["change"].get("cross_repository").is_none());
        old["change"]["number"] = json!(8);
        let back: PrSnapshot = serde_json::from_value(old).unwrap();
        assert_eq!(back.change.cross_repository, None);
    }

    #[test]
    fn merge_state_words() {
        for (w, s) in [
            ("CLEAN", MergeState::Clean),
            ("HAS_HOOKS", MergeState::Clean),
            ("BEHIND", MergeState::Behind),
            ("DIRTY", MergeState::Conflict),
            ("BLOCKED", MergeState::Blocked),
            ("DRAFT", MergeState::Blocked),
            ("UNSTABLE", MergeState::Unstable),
            ("UNKNOWN", MergeState::Unknown),
            ("WHATEVER", MergeState::Unknown),
        ] {
            assert_eq!(merge_state(w), s, "{w}");
        }
        assert_eq!(snap(&pr(json!({}))).change.mergeable, Some(true));
        let c = snap(&pr(json!({"mergeable": "CONFLICTING"})));
        assert_eq!(c.change.mergeable, Some(false));
        assert_eq!(
            snap(&pr(json!({"mergeable": "UNKNOWN"}))).change.mergeable,
            None
        );
    }

    /// GitHub folds a draft into `DRAFT` (a blocked merge state); the PR row still says
    /// `draft`, so the board can name it, and a draft with a conflict stays `dirty` for the
    /// conflict tracking.
    #[test]
    fn opened_and_ready_times_are_read() {
        use time::macros::datetime;
        let s = snap(&pr(json!({
            "createdAt": "2026-12-09T09:00:00Z",
            "readyEvents": {"nodes": [{"createdAt": "2026-12-09T11:00:00Z"}]},
        })));
        assert_eq!(s.change.opened_at, Some(datetime!(2026-12-09 9:00 UTC)));
        assert_eq!(s.change.ready_at, Some(datetime!(2026-12-09 11:00 UTC)));
        assert_eq!(
            s.change.ready_since(),
            Some(datetime!(2026-12-09 11:00 UTC))
        );
        let plain = snap(&pr(json!({})));
        assert_eq!(
            (plain.change.opened_at, plain.change.ready_at),
            (None, None)
        );
    }

    #[test]
    fn commit_message_headlines_are_kept_for_label_classification() {
        let s = snap(&pr(json!({
            "commits": {"totalCount": 1, "nodes": [{"commit": {
                "oid": "aaa", "messageHeadline": "fix(auth): refresh token",
                "authors": {"nodes": [{"user": {"login": "octo"}}]}
            }}]}
        })));
        assert_eq!(s.change.commits[0].message, "fix(auth): refresh token");
        assert_eq!(s.change.commits[0].authors, ["octo"]);
        assert!(super::super::query::ONE_PR_QUERY.contains("messageHeadline"));
    }

    #[test]
    fn a_draft_pr_reads_as_draft_on_its_row() {
        use crate::delivery::engine::project::row_snapshot;
        use crate::service::delivery::readiness::{Readiness, merge_readiness, tests::ready_pr};
        let draft = snap(&pr(json!({"isDraft": true, "mergeStateStatus": "DRAFT"})));
        assert_eq!(draft.change.merge_state, MergeState::Blocked);
        let row = row_snapshot(&draft);
        assert_eq!(row.mergeable.as_deref(), Some("draft"));
        let mut p = ready_pr(7);
        p.mergeable = row.mergeable;
        match merge_readiness(&[p]) {
            Readiness::NotReady(r) => assert_eq!(r.text(), "draft"),
            other => panic!("{other:?}"),
        }
        let conflicting = snap(&pr(json!({"isDraft": true, "mergeStateStatus": "DIRTY"})));
        assert_eq!(
            row_snapshot(&conflicting).mergeable.as_deref(),
            Some("dirty")
        );
        let ready = snap(&pr(json!({})));
        assert_eq!(row_snapshot(&ready).mergeable.as_deref(), Some("clean"));
    }

    #[test]
    fn check_states_and_rollup() {
        let run = |s: &str, c: Option<&str>| check_state(Some(s), c);
        assert_eq!(run("COMPLETED", Some("TIMED_OUT")), CheckState::Failing);
        assert_eq!(run("IN_PROGRESS", None), CheckState::Pending);
        assert_eq!(run("COMPLETED", Some("SUCCESS")), CheckState::Passing);
        assert_eq!(run("COMPLETED", Some("NEUTRAL")), CheckState::Neutral);
        assert_eq!(run("COMPLETED", Some("SKIPPED")), CheckState::Skipped);
        for c in [
            "FAILURE",
            "CANCELLED",
            "ACTION_REQUIRED",
            "STARTUP_FAILURE",
            "STALE",
        ] {
            assert_eq!(run("COMPLETED", Some(c)), CheckState::Failing, "{c}");
        }
        assert_eq!(check_state(None, Some("EXPECTED")), CheckState::Pending);
        assert_eq!(check_state(None, Some("PENDING")), CheckState::Pending);
        assert_eq!(check_state(None, Some("SUCCESS")), CheckState::Passing);
        assert_eq!(check_state(None, Some("ERROR")), CheckState::Failing);
        assert_eq!(check_state(None, Some("FAILURE")), CheckState::Failing);
        assert_eq!(rollup(Some("SUCCESS")), CheckRollup::Passing);
        assert_eq!(rollup(Some("EXPECTED")), CheckRollup::Pending);
        assert_eq!(rollup(Some("PENDING")), CheckRollup::Pending);
        assert_eq!(rollup(Some("ERROR")), CheckRollup::Failing);
        assert_eq!(rollup(Some("FAILURE")), CheckRollup::Failing);
        assert_eq!(rollup(None), CheckRollup::None);

        let p = pr(
            json!({"baseRef": {"branchProtectionRule": {"requiredStatusCheckContexts": ["build"],
                "requiredStatusChecks": []}},
            "latestHeadCheck": {"nodes": [{"commit": {"statusCheckRollup": {
            "state": "FAILURE",
            "contexts": {"pageInfo": {"hasNextPage": false}, "nodes": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED",
                 "conclusion": "TIMED_OUT", "detailsUrl": "https://x/1",
                 "checkSuite": {"app": {"slug": "actions"}}},
                {"__typename": "StatusContext", "context": "ci/legacy", "state": "EXPECTED",
                 "targetUrl": null}
            ]}}}}]}}),
        );
        let s = snap(&p);
        assert_eq!(s.checks.rollup, CheckRollup::Failing);
        assert!(s.checks.complete);
        assert_eq!(s.checks.items.len(), 2);
        let a = &s.checks.items[0];
        assert_eq!(
            (a.name.as_str(), a.state, a.required, a.source.as_deref()),
            ("build", CheckState::Failing, true, Some("actions"))
        );
        let b = &s.checks.items[1];
        assert_eq!(
            (b.name.as_str(), b.state, b.required),
            ("ci/legacy", CheckState::Pending, false)
        );
    }

    #[test]
    fn merge_method_from_parent_count() {
        let merged = |n: i64| {
            snap(&pr(
                json!({"state": "MERGED", "mergedAt": "2026-12-09T11:00:00Z",
                "mergeCommit": {"oid": "ccc", "parents": {"totalCount": n}}}),
            ))
        };
        let two = merged(2);
        assert_eq!(two.change.state, CrState::Merged);
        assert_eq!(two.change.merge_method, Some(MergeMethod::MergeCommit));
        assert_eq!(two.change.merge_commit_sha.as_deref(), Some("ccc"));
        assert!(two.change.merged_at.is_some());
        assert_eq!(merged(1).change.merge_method, Some(MergeMethod::Linear));
        assert_eq!(snap(&pr(json!({}))).change.merge_method, None);
    }

    #[test]
    fn truncated_lists_are_marked() {
        let node = json!({"isResolved": false, "isOutdated": false, "path": "a", "line": 1,
                          "comments": {"nodes": []}});
        let p = pr(json!({"reviewThreads": {"totalCount": 51, "nodes": vec![node; 50]}}));
        let s = snap(&p);
        assert!(!s.threads.complete);
        assert_eq!(s.threads.items.len(), 50);
        assert!(snap(&pr(json!({}))).threads.complete);
    }

    /// `latest` is the thread's last 20 comments, oldest first: `replies` keeps them without
    /// the first (finding) comment, and `last` is the newest.
    #[test]
    fn thread_replies_oldest_first_without_the_finding() {
        assert!(super::super::query::ONE_PR_QUERY.contains("latest: comments(last: 20)"));
        let c = |id: &str, who: &str| {
            json!({"id": id, "author": {"__typename": "User", "login": who}, "body": id,
                   "createdAt": "2026-12-09T11:05:00Z"})
        };
        let th = |latest: Vec<serde_json::Value>| {
            json!({"reviewThreads": {"totalCount": 1, "nodes": [{
                "isResolved": false, "isOutdated": false,
                "comments": {"nodes": [c("f", "codex")]}, "latest": {"nodes": latest}}]}})
        };
        let s = snap(&pr(th(vec![
            c("f", "codex"),
            c("r1", "octo"),
            c("r2", "codex"),
        ])));
        let t = &s.threads.items[0];
        let ids: Vec<&str> = t.replies.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["r1", "r2"]);
        assert_eq!(t.last.as_ref().map(|l| l.id.as_str()), Some("r2"));
        // Only the finding: no replies and no `last`.
        let s = snap(&pr(th(vec![c("f", "codex")])));
        assert!(s.threads.items[0].replies.is_empty());
        assert!(s.threads.items[0].last.is_none());
    }

    #[test]
    fn long_comment_is_cut() {
        let body = "x".repeat(5_000);
        let p = pr(json!({"comments": {"totalCount": 1, "nodes": [{
            "id": "c1", "author": {"__typename": "Bot", "login": "ci"}, "body": body,
            "createdAt": "2026-12-09T10:00:00Z", "url": null}]}}));
        let s = snap(&p);
        assert_eq!(
            s.conversation.comments[0].body.chars().count(),
            COMMENT_BODY_MAX
        );
        assert!(s.conversation.comments[0].author.as_ref().unwrap().bot);
    }

    /// A thread reply's verdict and Axle's attribution are read from its whole body, past
    /// the cut and across multibyte text; the kept body stays bounded.
    #[test]
    fn reply_marks_are_read_before_the_cut() {
        use crate::delivery::engine::model::ReplyMarks;
        use crate::delivery::engine::review::{AXLE_REVIEW_REPLY_MARKER, verdict_marker};
        let reply = |body: String| {
            let th = json!({"reviewThreads": {"totalCount": 1, "nodes": [{
                "isResolved": false, "isOutdated": false,
                "comments": {"nodes": [{"id": "f", "body": "finding",
                    "createdAt": "2026-12-09T11:00:00Z"}]},
                "latest": {"nodes": [{"id": "r1",
                    "author": {"__typename": "Bot", "login": "axle-engine"},
                    "body": body, "createdAt": "2026-12-09T11:05:00Z"}]}}]}});
            snap(&pr(th)).threads.items[0].replies[0].clone()
        };
        let long = "é".repeat(COMMENT_BODY_MAX + 500);
        let footer = format!("\n\n— mac/claude-code · axl-0123abcd\n{AXLE_REVIEW_REPLY_MARKER}");
        // Marker and attribution both past the cut.
        let r = reply(format!("{long}\n{}{footer}", verdict_marker("invalid")));
        assert_eq!(r.body.chars().count(), COMMENT_BODY_MAX);
        assert!(!r.body.contains("axl:verdict"));
        assert_eq!(
            r.reply,
            Some(ReplyMarks {
                verdict: Some("invalid".into()),
                axle: true
            })
        );
        // The marker straddling the cut.
        let pad = "é".repeat(COMMENT_BODY_MAX - 10);
        let r = reply(format!("{pad}{}", verdict_marker("stale")));
        assert_eq!(r.reply.unwrap().verdict.as_deref(), Some("stale"));
        // A footer that is not the last thing (copied, then more text): no attribution.
        let r = reply(format!("{}{footer}\nmore", verdict_marker("invalid")));
        assert!(!r.reply.unwrap().axle);
        // A malformed task id: no attribution.
        let r = reply(format!(
            "x\n\n— a · axl-0123abcz\n{AXLE_REVIEW_REPLY_MARKER}"
        ));
        assert_eq!(r.reply, Some(ReplyMarks::default()));
        // A prefix that ends with a footer, its body cut right after it, is no attribution.
        let head = format!(
            "{}{footer}",
            "x".repeat(COMMENT_BODY_MAX - footer.chars().count())
        );
        let r = reply(format!("{head} and then more text"));
        assert!(r.body.ends_with(AXLE_REVIEW_REPLY_MARKER));
        assert!(!r.reply.unwrap().axle);
    }

    #[test]
    fn updated_at_and_review_ids_are_read() {
        let p = pr(
            json!({"updatedAt": "2026-12-09T11:30:05Z", "reviews": {"nodes": [
            {"id": "PRR_kw1", "author": {"__typename": "User", "login": "r"}, "state": "APPROVED"},
            {"author": {"__typename": "User", "login": "q"}, "state": "COMMENTED"}]}}),
        );
        let s = snap(&p);
        assert_eq!(
            s.change.updated_at,
            Some(datetime!(2026-12-09 11:30:05 UTC))
        );
        assert_eq!(s.reviews.items[0].id.as_deref(), Some("PRR_kw1"));
        assert_eq!(s.reviews.items[1].id, None);
        // Not sent (an older query, a fake): unknown, not an error.
        assert_eq!(snap(&pr(json!({}))).change.updated_at, None);
    }

    #[test]
    fn reviews_carry_comment_counts() {
        let p = pr(json!({"reviews": {"nodes": [
            {"author": {"__typename": "Bot", "login": "codex"}, "state": "COMMENTED",
             "commit": {"oid": "aaa"}, "comments": {"totalCount": 2}},
            {"author": {"__typename": "User", "login": "r"}, "state": "APPROVED"}]}}));
        let items = snap(&p).reviews.items;
        assert_eq!(items[0].comments, Some(2));
        assert_eq!(items[1].comments, None);
    }

    #[test]
    fn reviews_map_access_and_drop_pending() {
        let rv = |a: &str, st: &str| {
            json!({"author": {"__typename": "User", "login": "r"},
            "authorAssociation": a, "state": st, "submittedAt": "2026-12-09T10:00:00Z",
            "commit": {"oid": "aaa"}})
        };
        let p = pr(json!({"reviews": {"nodes": [
            rv("MEMBER", "APPROVED"), rv("FIRST_TIMER", "CHANGES_REQUESTED"),
            rv("MANNEQUIN", "COMMENTED"), rv("OWNER", "PENDING"), rv("OWNER", "DISMISSED")]}}));
        let items = snap(&p).reviews.items;
        assert_eq!(items.len(), 4);
        assert_eq!(
            (items[0].access, items[0].verdict),
            (Access::Member, Verdict::Approved)
        );
        assert_eq!(
            (items[1].access, items[1].verdict),
            (Access::None, Verdict::ChangesRequested)
        );
        assert_eq!(
            (items[2].access, items[2].verdict),
            (Access::Unknown, Verdict::Commented)
        );
        assert_eq!(
            (items[3].access, items[3].verdict),
            (Access::Owner, Verdict::Dismissed)
        );
        assert_eq!(items[0].head_sha.as_deref(), Some("aaa"));
    }

    #[test]
    fn reviews_keep_each_reviewers_history() {
        // Two Codex rounds and a reviewer's change request answered by their approval:
        // every review is kept, oldest first, not only each reviewer's latest.
        let rv = |who: &str, kind: &str, st: &str, sha: &str, at: &str, n: i64| {
            json!({"author": {"__typename": kind, "login": who}, "authorAssociation": "MEMBER",
            "state": st, "submittedAt": at, "commit": {"oid": sha}, "comments": {"totalCount": n}})
        };
        let p = pr(json!({"reviews": {"totalCount": 4, "nodes": [
            rv("chatgpt-codex-connector", "Bot", "COMMENTED", "aaa", "2026-12-09T10:00:00Z", 2),
            rv("r", "User", "CHANGES_REQUESTED", "aaa", "2026-12-09T10:05:00Z", 0),
            rv("chatgpt-codex-connector", "Bot", "COMMENTED", "bbb", "2026-12-09T11:00:00Z", 0),
            rv("r", "User", "APPROVED", "bbb", "2026-12-09T11:05:00Z", 0)]}}));
        let s = snap(&p);
        assert!(s.reviews.complete);
        let shas: Vec<_> = s
            .reviews
            .items
            .iter()
            .map(|r| r.head_sha.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(shas, ["aaa", "aaa", "bbb", "bbb"]);
        let standing = s.reviews.standing();
        assert_eq!(standing.len(), 1);
        assert_eq!(standing[0].verdict, Verdict::Approved);
        // More reviews than the read returned: marked incomplete.
        let p = pr(json!({"reviews": {"totalCount": 101, "nodes": [
            rv("r", "User", "APPROVED", "bbb", "2026-12-09T11:05:00Z", 0)]}}));
        assert!(!snap(&p).reviews.complete);
    }

    /// A null node (a deleted review, thread, comment) fills its slot in the page and in
    /// `totalCount`: a page holding every slot is complete, one short of it is not.
    #[test]
    fn null_nodes_count_toward_completeness() {
        let rv = json!({"author": {"__typename": "User", "login": "r"}, "state": "APPROVED",
            "submittedAt": "2026-12-09T11:05:00Z", "commit": {"oid": "aaa"}});
        let cm = json!({"id": "c1", "author": {"__typename": "User", "login": "r"}, "body": "x",
            "createdAt": "2026-12-09T11:05:00Z"});
        let th = json!({"isResolved": false, "isOutdated": false});
        let commit = json!({"commit": {"oid": "aaa", "messageHeadline": "m"}});
        let file = json!({"path": "a.rs", "additions": 1, "deletions": 0});
        for (total, complete) in [(3, true), (4, false)] {
            let conn = |node: &serde_json::Value| json!({"totalCount": total, "nodes": [null, node, null]});
            let s = snap(&pr(json!({
                "reviews": conn(&rv), "comments": conn(&cm), "reviewThreads": conn(&th),
                "commits": conn(&commit), "files": conn(&file),
            })));
            assert_eq!(s.reviews.items.len(), 1);
            assert_eq!(s.reviews.complete, complete, "reviews {total}");
            assert_eq!(s.conversation.comments.len(), 1);
            assert_eq!(s.conversation.complete, complete, "comments {total}");
            assert_eq!(s.threads.items.len(), 1);
            assert_eq!(s.threads.complete, complete, "threads {total}");
            assert_eq!(s.change.commits_complete, complete, "commits {total}");
            assert_eq!(s.change.files_complete, complete, "files {total}");
        }
    }

    /// `reviews(last: N)` returns the newest N reviews oldest first, so the later node is the
    /// newer review and `standing()` keeps it even without submission times.
    #[test]
    fn last_n_reviews_read_oldest_first() {
        let rv = |st: &str| {
            json!({"author": {"__typename": "User", "login": "r"}, "state": st,
            "commit": {"oid": "aaa"}})
        };
        let p = pr(json!({"reviews": {"totalCount": 150, "nodes": [
            rv("CHANGES_REQUESTED"), rv("APPROVED")]}}));
        let s = snap(&p);
        assert!(!s.reviews.complete);
        let standing = s.reviews.standing();
        assert_eq!(standing.len(), 1);
        assert_eq!(standing[0].verdict, Verdict::Approved);
        assert!(super::super::query::ONE_PR_QUERY.contains("reviews(last: 100)"));
    }

    #[test]
    fn required_comes_from_the_protection_rule() {
        let checks = json!({"latestHeadCheck": {"nodes": [{"commit": {"statusCheckRollup": {
            "state": "SUCCESS",
            "contexts": {"pageInfo": {"hasNextPage": false}, "nodes": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS"},
                {"__typename": "StatusContext", "context": "ci/legacy", "state": "SUCCESS"}]}}}}]}});
        let mut protected = checks.clone();
        protected["baseRef"] = json!({"branchProtectionRule": {
            "requiredStatusCheckContexts": ["ci/legacy"], "requiredStatusChecks": [{"context": "build"}]}});
        let req: Vec<bool> = snap(&pr(protected))
            .checks
            .items
            .iter()
            .map(|c| c.required)
            .collect();
        assert_eq!(req, [true, true]);
        let mut unprotected = checks;
        unprotected["baseRef"] = json!({"branchProtectionRule": null});
        let req: Vec<bool> = snap(&pr(unprotected))
            .checks
            .items
            .iter()
            .map(|c| c.required)
            .collect();
        assert_eq!(req, [false, false]);
    }

    #[test]
    fn dropped_comment_marks_conversation_incomplete() {
        let p = pr(json!({"comments": {"totalCount": 1, "nodes": [{
            "id": "c1", "body": "x", "createdAt": null}]}}));
        let s = snap(&p);
        assert!(s.conversation.comments.is_empty());
        assert!(!s.conversation.complete);
    }

    #[test]
    fn review_without_author_is_kept_as_ghost() {
        let p = pr(json!({"reviews": {"nodes": [{
            "author": null, "authorAssociation": "OWNER", "state": "CHANGES_REQUESTED",
            "submittedAt": "2026-12-09T10:00:00Z", "commit": {"oid": "aaa"}}]}}));
        let items = snap(&p).reviews.items;
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].reviewer,
            Person {
                login: "ghost".into(),
                bot: false
            }
        );
        assert_eq!(items[0].access, Access::Unknown);
        assert_eq!(items[0].verdict, Verdict::ChangesRequested);
    }
}

#[cfg(test)]
mod clip_body_tests {
    use super::*;
    use crate::delivery::followups::revert_marks;

    #[test]
    fn a_long_body_keeps_its_revert_lines_past_the_cut() {
        let short = "This reverts commit abcdef1.";
        assert_eq!(clip_body(short), short);
        let body = format!(
            "{}\nmore text\nThis reverts commit abcdef1234.\nReverts o/r#7\n",
            "x".repeat(BODY_MAX + 10)
        );
        let clipped = clip_body(&body);
        assert!(clipped.starts_with(&"x".repeat(BODY_MAX)));
        assert!(!clipped.contains("more text"));
        let marks = revert_marks("Undo", Some(&clipped), "o/r");
        assert_eq!(marks.sha.as_deref(), Some("abcdef1234"));
        assert_eq!(marks.number, Some(7));
    }
}

#[cfg(test)]
mod main_view_tests {
    use serde_json::json;

    use super::*;

    fn named(v: serde_json::Value) -> Named {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn the_default_branch_head_maps_with_its_required_checks() {
        let r = named(json!({
            "name": "main",
            "target": {"oid": "mmm1", "statusCheckRollup": {"state": "FAILURE",
                "contexts": {"pageInfo": {"hasNextPage": false}, "nodes": [
                    {"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                     "conclusion": "FAILURE", "checkSuite": {"app": {"slug": "actions"}}},
                    {"__typename": "StatusContext", "context": "ci/docs", "state": "SUCCESS"}
                ]}}},
            "branchProtectionRule": {"requiredStatusCheckContexts": [],
                "requiredStatusChecks": [{"context": "test"}, {"context": "e2e"}]}
        }));
        let rulesets = serde_json::from_value(json!({"totalCount": 0, "nodes": []})).unwrap();
        let m = main_view(&r, Some(&rulesets)).expect("a commit target maps");
        // Every required name, including `e2e`, which has not reported on this head.
        assert_eq!(m.required, vec!["e2e".to_string(), "test".to_string()]);
        assert_eq!((m.branch.as_str(), m.sha.as_str()), ("main", "mmm1"));
        assert_eq!(m.checks.rollup, CheckRollup::Failing);
        let test = &m.checks.items[0];
        assert_eq!(
            (test.name.as_str(), test.state, test.required),
            ("test", CheckState::Failing, true)
        );
        assert!(!m.checks.items[1].required);
        assert_eq!(m.failing(), vec!["test"]);
    }

    #[test]
    fn a_ref_without_a_commit_has_no_main_view() {
        let rulesets = serde_json::from_value(json!({"totalCount": 0, "nodes": []})).unwrap();
        assert_eq!(
            main_view(&named(json!({"name": "main"})), Some(&rulesets)),
            None
        );
        assert_eq!(
            main_view(
                &named(json!({"name": "main", "target": {}})),
                Some(&rulesets)
            ),
            None
        );
        // No checks on main's head yet: neither red nor green (CI has not reported).
        let m = main_view(
            &named(json!({"name": "main", "target": {"oid": "m"}})),
            Some(&rulesets),
        )
        .unwrap();
        assert_eq!(m.checks.rollup, CheckRollup::None);
        assert!(!m.is_red() && !m.is_green());
    }
}
