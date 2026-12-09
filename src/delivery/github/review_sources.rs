//! Review sources: which reviews of a pull request **prove** a review round, for auto-complete
//! and the auto-merge gate (docs/superpowers/specs/2026-12-09-auto-merge-proven-reviews-design.md).
//!
//! A proof is a PR review (`APPROVED` or `COMMENTED`) on a commit, or a Codex receipt in the
//! conversation, by a reviewer that **qualifies**:
//!
//! - a GitHub App (`Bot`), or an account with write access (`OWNER`, `MEMBER`,
//!   `COLLABORATOR`);
//! - not the PR's author, not a GitHub user on its last commits, not one of
//!   `delivery.agent_identity`, not the merge token's user (when known);
//! - never `github-actions` (a workflow can approve with the repository token);
//! - on `review.reviewers` when that list is set.
//!
//! A successful check run or commit status on a commit, from an app (or account) on
//! `review.check_apps`, is a proof too.
//!
//! Receipts count only from a `Bot` whose login is exactly Codex's. A proof on an older head
//! carries over to the current one only when the PR's diff is identical at both
//! (`ReviewMarks::diff_heads`, kept by `review_rounds`' patch hash). Pure rules.

use time::OffsetDateTime;

use super::api::{GqlActor, GqlPull, parse_time};
use crate::domain::ReviewMarks;
use crate::settings::{Effective, normalize_login};

/// Codex's GitHub App login (GraphQL leaves the `[bot]` suffix out, REST keeps it).
pub const CODEX_LOGIN: &str = "chatgpt-codex-connector";
/// The Actions token's account: never a reviewer.
const ACTIONS_LOGIN: &str = "github-actions";
/// The associations that mean write access to the repository.
const WRITE_ASSOCIATIONS: &[&str] = &["OWNER", "MEMBER", "COLLABORATOR"];

/// Who may prove a review round on a project's PRs (from its settings).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewPolicy {
    /// `review.reviewers`, normalised; empty: every qualifying reviewer.
    pub reviewers: Vec<String>,
    /// `delivery.agent_identity`, normalised: never reviewers.
    pub agent_identity: Vec<String>,
    /// The merge token's user, when Axle knows it.
    pub merge_user: Option<String>,
    /// `review.check_apps`, normalised: apps whose successful check on a commit proves a
    /// round.
    pub check_apps: Vec<String>,
}

impl ReviewPolicy {
    pub fn from_settings(e: &Effective) -> Self {
        Self {
            reviewers: e.review_reviewers(),
            agent_identity: e.agent_identity(),
            merge_user: None,
            check_apps: e.review_check_apps(),
        }
    }
}

/// Where a proof came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofSource {
    /// A PR review on GitHub.
    Review,
    /// A clean round in Codex's receipt or summary comment.
    CodexReceipt,
    /// A successful check run by an app on `review.check_apps`.
    CheckRun,
    /// A successful commit status by an app or account on `review.check_apps`.
    CommitStatus,
}

impl ProofSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Review => "GitHub review",
            Self::CodexReceipt => "Codex receipt",
            Self::CheckRun => "check run",
            Self::CommitStatus => "commit status",
        }
    }
}

/// One proven review round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewProof {
    pub source: ProofSource,
    /// The reviewer's login, normalised.
    pub reviewer: String,
    /// Lowercase; a receipt may give a prefix (7 characters or more).
    pub head_sha: String,
    /// No findings: an approval, a review with no comments, or a clean receipt.
    pub clean: bool,
    pub at: Option<OffsetDateTime>,
    /// Where GitHub shows it (the review, the comment, the check), when known.
    pub url: Option<String>,
}

impl ReviewProof {
    /// Whether it was made on `sha` (a prefix on either side matches).
    pub fn on(&self, sha: &str) -> bool {
        same_sha(&self.head_sha, sha)
    }
}

fn same_sha(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    !a.is_empty() && !b.is_empty() && (a.starts_with(&b) || b.starts_with(&a))
}

/// Whether `actor` is Codex's GitHub App: a `Bot` with exactly Codex's login.
pub fn is_codex_bot(actor: &GqlActor) -> bool {
    actor.typename.as_deref() == Some("Bot")
        && normalize_login(&actor.login).as_deref() == Some(CODEX_LOGIN)
}

/// The logins whose reviews never prove anything on `p`: its author, the GitHub users on its
/// commits, the agents' accounts and the merge token's user.
pub fn excluded(p: &GqlPull, policy: &ReviewPolicy) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |login: &str| {
        if let Some(l) = normalize_login(login)
            && !out.contains(&l)
        {
            out.push(l);
        }
    };
    if let Some(a) = &p.author {
        add(&a.login);
    }
    for c in p.commits.iter().flat_map(|c| &c.nodes) {
        for who in [&c.commit.author, &c.commit.committer]
            .into_iter()
            .flatten()
        {
            if let Some(u) = &who.user {
                add(&u.login);
            }
        }
    }
    for l in &policy.agent_identity {
        add(l);
    }
    if let Some(l) = &policy.merge_user {
        add(l);
    }
    out
}

/// Whether `actor` (with its `association` to the repository, when GitHub said) may prove a
/// review round, given the `excluded` logins.
pub fn qualifies(
    actor: &GqlActor,
    association: Option<&str>,
    excluded: &[String],
    policy: &ReviewPolicy,
) -> bool {
    let Some(login) = normalize_login(&actor.login) else {
        return false;
    };
    let trusted = actor.typename.as_deref() == Some("Bot")
        || association.is_some_and(|a| WRITE_ASSOCIATIONS.contains(&a));
    trusted
        && login != ACTIONS_LOGIN
        && !excluded.contains(&login)
        && (policy.reviewers.is_empty() || policy.reviewers.contains(&login))
}

/// Every proof on `p`, on any head, oldest first.
pub fn proofs(p: &GqlPull, policy: &ReviewPolicy) -> Vec<ReviewProof> {
    let excluded = excluded(p, policy);
    let mut out = Vec::new();
    for r in &p.reviews.nodes {
        let (Some(author), Some(commit)) = (&r.author, &r.commit) else {
            continue;
        };
        if !matches!(r.state.as_str(), "APPROVED" | "COMMENTED")
            || !qualifies(author, r.author_association.as_deref(), &excluded, policy)
        {
            continue;
        }
        out.push(ReviewProof {
            source: ProofSource::Review,
            reviewer: normalize_login(&author.login).unwrap_or_default(),
            head_sha: commit.oid.to_ascii_lowercase(),
            clean: r.state == "APPROVED" || r.comments.as_ref().is_some_and(|c| c.total_count == 0),
            at: parse_time(r.submitted_at.as_deref()),
            url: r.url.clone(),
        });
    }
    // Codex left review comments on `sha`: a summary that does not say is not clean.
    let findings_on = |sha: &str| {
        p.reviews.nodes.iter().any(|r| {
            r.author.as_ref().is_some_and(is_codex_bot)
                && r.comments.as_ref().is_none_or(|c| c.total_count > 0)
                && r.commit.as_ref().is_some_and(|c| same_sha(&c.oid, sha))
        })
    };
    for c in &p.comments.nodes {
        let Some(author) = &c.author else {
            continue;
        };
        if !is_codex_bot(author) || !qualifies(author, None, &excluded, policy) {
            continue;
        }
        for r in crate::service::delivery::auto_complete::receipts(&c.body) {
            let clean = !r.summary || r.findings.map_or_else(|| !findings_on(&r.sha), |f| !f);
            if clean {
                out.push(ReviewProof {
                    source: ProofSource::CodexReceipt,
                    reviewer: CODEX_LOGIN.into(),
                    head_sha: r.sha,
                    clean: true,
                    at: parse_time(c.created_at.as_deref()),
                    url: c.url.clone(),
                });
            }
        }
    }
    out.extend(check_proofs(p, &excluded, policy));
    out.sort_by_key(|p| p.at);
    out
}

/// The successful check runs and commit statuses on `p`'s last commit by an app (or
/// account) on `policy.check_apps`, one proof each, never by an `excluded` login or
/// `github-actions` unless the list names it.
pub fn check_proofs(p: &GqlPull, excluded: &[String], policy: &ReviewPolicy) -> Vec<ReviewProof> {
    if policy.check_apps.is_empty() {
        return Vec::new();
    }
    let allowed = |who: &str| {
        normalize_login(who).filter(|l| policy.check_apps.contains(l) && !excluded.contains(l))
    };
    let mut out = Vec::new();
    for c in p.head_commit.iter().flat_map(|n| &n.nodes) {
        let sha = c.commit.oid.to_ascii_lowercase();
        let contexts = c
            .commit
            .status_check_rollup
            .iter()
            .flat_map(|r| &r.contexts.nodes);
        for x in contexts {
            let (source, who, ok, url) = match x.typename.as_deref() {
                Some("CheckRun") => (
                    ProofSource::CheckRun,
                    x.check_suite
                        .as_ref()
                        .and_then(|s| s.app.as_ref())
                        .map(|a| a.slug.as_str()),
                    x.conclusion.as_deref() == Some("SUCCESS"),
                    x.permalink.clone(),
                ),
                Some("StatusContext") => (
                    ProofSource::CommitStatus,
                    x.creator.as_ref().map(|u| u.login.as_str()),
                    x.state.as_deref() == Some("SUCCESS"),
                    x.target_url.clone(),
                ),
                _ => continue,
            };
            let Some(reviewer) = who.and_then(allowed) else {
                continue;
            };
            if ok {
                out.push(ReviewProof {
                    source,
                    reviewer,
                    head_sha: sha.clone(),
                    clean: true,
                    at: None,
                    url,
                });
            }
        }
    }
    out
}

/// The proofs that count for `head`: those made on it, and those made on an earlier head
/// whose diff is identical (`marks.diff_heads`, while `marks.diff_head` is `head`).
pub fn effective(proofs: &[ReviewProof], head: &str, marks: &ReviewMarks) -> Vec<ReviewProof> {
    let carried = marks
        .diff_head
        .as_deref()
        .is_some_and(|d| same_sha(d, head));
    proofs
        .iter()
        .filter(|p| p.on(head) || (carried && marks.diff_heads.iter().any(|h| p.on(h))))
        .cloned()
        .collect()
}

/// The distinct reviewers among `proofs`.
pub fn reviewers(proofs: &[ReviewProof]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in proofs {
        if !out.contains(&p.reviewer) {
            out.push(p.reviewer.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::github::api::GqlResponse;
    use serde_json::{Value, json};

    const HEAD: &str = "324d055fd60a83401e6d79767ec44871d1ccf699";
    const OLD: &str = "e2c79055aaaa1111bbbb2222cccc3333dddd4444";

    fn pull(reviews: Value, comments: Value) -> GqlPull {
        let r: GqlResponse = serde_json::from_value(json!({ "data": { "repository": {
            "pullRequest": {
                "state": "OPEN", "isDraft": false, "headRefOid": HEAD,
                "author": { "__typename": "User", "login": "owner" },
                "commits": { "nodes": [
                    { "commit": { "author": { "user": { "login": "Pusher" } },
                                  "committer": { "user": null } } }
                ]},
                "reviews": { "nodes": reviews },
                "comments": { "nodes": comments },
                "reviewThreads": { "totalCount": 0, "pageInfo": { "hasNextPage": false },
                                   "nodes": [] }
            }
        }}}))
        .unwrap();
        r.data.unwrap().repository.unwrap().pull_request.unwrap()
    }

    fn review(kind: &str, who: &str, assoc: &str, state: &str, sha: &str) -> Value {
        json!({ "state": state, "authorAssociation": assoc,
                "author": { "__typename": kind, "login": who },
                "commit": { "oid": sha }, "comments": { "totalCount": 0 } })
    }

    fn logins(p: &GqlPull, policy: &ReviewPolicy) -> Vec<String> {
        reviewers(&proofs(p, policy))
    }

    #[test]
    fn bots_and_write_access_qualify() {
        let p = pull(
            json!([
                review("Bot", "coderabbitai", "NONE", "COMMENTED", HEAD),
                review("User", "alice", "MEMBER", "APPROVED", HEAD),
                review("User", "bob", "COLLABORATOR", "COMMENTED", HEAD),
            ]),
            json!([]),
        );
        assert_eq!(
            logins(&p, &ReviewPolicy::default()),
            ["coderabbitai", "alice", "bob"]
        );
    }

    #[test]
    fn a_drive_by_review_never_counts() {
        let p = pull(
            json!([
                review("User", "stranger", "NONE", "APPROVED", HEAD),
                review("User", "fan", "CONTRIBUTOR", "APPROVED", HEAD),
                review("User", "nobody", "", "APPROVED", HEAD),
            ]),
            json!([]),
        );
        assert!(proofs(&p, &ReviewPolicy::default()).is_empty());
    }

    #[test]
    fn github_actions_never_counts() {
        let p = pull(
            json!([
                review("Bot", "github-actions", "NONE", "APPROVED", HEAD),
                review("Bot", "github-actions[bot]", "NONE", "APPROVED", HEAD),
            ]),
            json!([]),
        );
        assert!(proofs(&p, &ReviewPolicy::default()).is_empty());
    }

    #[test]
    fn the_author_commit_users_and_agents_are_excluded() {
        let p = pull(
            json!([
                review("User", "Owner", "OWNER", "COMMENTED", HEAD),
                review("User", "pusher", "MEMBER", "APPROVED", HEAD),
                review("Bot", "agent-app", "NONE", "APPROVED", HEAD),
                review("User", "merger", "MEMBER", "APPROVED", HEAD),
            ]),
            json!([]),
        );
        let policy = ReviewPolicy {
            agent_identity: vec!["agent-app".into()],
            merge_user: Some("merger".into()),
            ..ReviewPolicy::default()
        };
        assert!(proofs(&p, &policy).is_empty(), "{:?}", proofs(&p, &policy));
        assert_eq!(
            excluded(&p, &policy),
            ["owner", "pusher", "agent-app", "merger"]
        );
    }

    #[test]
    fn the_allow_list_narrows() {
        let p = pull(
            json!([
                review("Bot", "coderabbitai", "NONE", "COMMENTED", HEAD),
                review("User", "alice", "MEMBER", "APPROVED", HEAD),
            ]),
            json!([]),
        );
        let policy = ReviewPolicy {
            reviewers: vec!["alice".into()],
            ..ReviewPolicy::default()
        };
        assert_eq!(logins(&p, &policy), ["alice"]);
    }

    #[test]
    fn change_requests_dismissals_and_pending_reviews_are_not_proofs() {
        let p = pull(
            json!([
                review("User", "alice", "MEMBER", "CHANGES_REQUESTED", HEAD),
                review("User", "alice", "MEMBER", "DISMISSED", HEAD),
                review("User", "alice", "MEMBER", "PENDING", HEAD),
            ]),
            json!([]),
        );
        assert!(proofs(&p, &ReviewPolicy::default()).is_empty());
    }

    #[test]
    fn codex_is_the_bot_with_its_exact_login() {
        let receipt = format!("**Reviewed commit:** `{}`", &HEAD[..10]);
        let comment = |kind: &str, login: &str| json!({ "author": { "__typename": kind, "login": login }, "body": receipt });
        let p = pull(
            json!([]),
            json!([
                comment("User", "my-codex-fan"),
                comment("Bot", "codex-imitator"),
                comment("User", CODEX_LOGIN),
            ]),
        );
        assert!(proofs(&p, &ReviewPolicy::default()).is_empty());
        let p = pull(json!([]), json!([comment("Bot", CODEX_LOGIN)]));
        let got = proofs(&p, &ReviewPolicy::default());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].source, ProofSource::CodexReceipt);
        assert!(got[0].on(HEAD) && got[0].clean);
        assert!(is_codex_bot(&GqlActor {
            typename: Some("Bot".into()),
            login: "chatgpt-codex-connector[bot]".into(),
        }));
    }

    #[test]
    fn a_summary_with_findings_is_no_proof() {
        let summary = format!(
            "<!-- codex-review-state:v1 {{\"code_review\":{{\"commit_sha\":\"{HEAD}\",\
             \"has_any_findings\":true,\"status\":\"completed\"}}}} -->"
        );
        let p = pull(
            json!([]),
            json!([{ "author": { "__typename": "Bot", "login": CODEX_LOGIN }, "body": summary }]),
        );
        assert!(proofs(&p, &ReviewPolicy::default()).is_empty());
    }

    fn with_checks(contexts: Value) -> GqlPull {
        let r: GqlResponse = serde_json::from_value(json!({ "data": { "repository": {
            "pullRequest": {
                "state": "OPEN", "isDraft": false, "headRefOid": HEAD,
                "author": { "__typename": "User", "login": "owner" },
                "headCommit": { "nodes": [{ "commit": {
                    "oid": HEAD, "statusCheckRollup": { "contexts": { "nodes": contexts } }
                } }] },
                "reviews": { "nodes": [] },
                "comments": { "nodes": [] },
                "reviewThreads": { "totalCount": 0, "pageInfo": { "hasNextPage": false },
                                   "nodes": [] }
            }
        }}}))
        .unwrap();
        r.data.unwrap().repository.unwrap().pull_request.unwrap()
    }

    fn check_run(app: &str, conclusion: Option<&str>) -> Value {
        json!({ "__typename": "CheckRun", "name": "review", "conclusion": conclusion,
                "permalink": format!("https://github.com/acme/web/runs/{app}"),
                "checkSuite": { "app": { "slug": app } } })
    }

    #[test]
    fn an_allow_listed_apps_successful_check_is_a_proof() {
        let p = with_checks(json!([
            check_run("review-bot", Some("SUCCESS")),
            check_run("other-ci", Some("SUCCESS")),
            check_run("slow-bot", None),
            check_run("sad-bot", Some("FAILURE")),
            check_run("neutral-bot", Some("NEUTRAL")),
            { "__typename": "StatusContext", "context": "review/human", "state": "SUCCESS",
              "targetUrl": "https://ci.example/1", "creator": { "login": "Status-Bot" } },
            { "__typename": "StatusContext", "context": "review/owner", "state": "SUCCESS",
              "creator": { "login": "owner" } },
        ]));
        // Off by default: checks never prove a round.
        assert!(proofs(&p, &ReviewPolicy::default()).is_empty());
        let policy = ReviewPolicy {
            check_apps: [
                "review-bot",
                "slow-bot",
                "sad-bot",
                "neutral-bot",
                "status-bot",
                "owner",
            ]
            .map(String::from)
            .to_vec(),
            ..ReviewPolicy::default()
        };
        let got = proofs(&p, &policy);
        let seen: Vec<(&str, ProofSource)> = got
            .iter()
            .map(|p| (p.reviewer.as_str(), p.source))
            .collect();
        // Only successes, only listed apps, and never the PR's author.
        assert_eq!(
            seen,
            [
                ("review-bot", ProofSource::CheckRun),
                ("status-bot", ProofSource::CommitStatus)
            ]
        );
        assert!(got.iter().all(|p| p.on(HEAD) && p.clean));
        assert_eq!(
            got[0].url.as_deref(),
            Some("https://github.com/acme/web/runs/review-bot")
        );
        assert_eq!(got[1].url.as_deref(), Some("https://ci.example/1"));
        assert_eq!(reviewers(&got), ["review-bot", "status-bot"]);
    }

    #[test]
    fn older_heads_carry_over_only_with_an_identical_diff() {
        let p = pull(
            json!([review("Bot", "coderabbitai", "NONE", "APPROVED", OLD)]),
            json!([]),
        );
        let all = proofs(&p, &ReviewPolicy::default());
        let mut marks = ReviewMarks::default();
        assert!(
            effective(&all, HEAD, &marks).is_empty(),
            "no hash: no carry"
        );
        // A rebase, a merge from the base or a restack after a squashed parent, with the same
        // patch: the head is in the same hash's list.
        marks.diff_head = Some(HEAD.into());
        marks.diff_heads = vec![OLD.into(), HEAD.into()];
        assert_eq!(effective(&all, HEAD, &marks).len(), 1);
        // A changed diff starts a new list without the old head.
        marks.diff_heads = vec![HEAD.into()];
        assert!(effective(&all, HEAD, &marks).is_empty());
        // The list says nothing for a head that is not `diff_head`.
        marks.diff_head = Some(OLD.into());
        marks.diff_heads = vec![OLD.into()];
        assert!(effective(&all, HEAD, &marks).is_empty());
    }
}
