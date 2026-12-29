//! GitHub webhooks: the `X-Hub-Signature-256` check and the events the engine cares about,
//! parsed into neutral hints (`engine::webhook`). Nothing here reads or writes the store.

use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::delivery::engine::model::{Check, CrState, ForgeKind, ForgeRepo, Person, Verdict};
use crate::delivery::engine::webhook::{
    CheckFact, Fact, GroupChange, GroupFact, PrFact, PushFact, QueueMove, ReviewFact,
    WebhookDelivery, WebhookError, WebhookHint, WebhookKind,
};

/// The signature header: `sha256=<hex of HMAC-SHA256(secret, body)>`.
pub const SIGNATURE_HEADER: &str = "x-hub-signature-256";
/// The event name header.
pub const EVENT_HEADER: &str = "x-github-event";
/// The delivery id header (the same on a redelivery).
pub const DELIVERY_HEADER: &str = "x-github-delivery";

/// The commit id of a deleted branch's `after`.
const NULL_SHA: &str = "0000000000000000000000000000000000000000";

/// Whether `header` is the HMAC-SHA256 of `body` under `secret`, compared in constant time.
/// `None`, a missing `sha256=` prefix or bad hex is `false`.
pub fn verify_signature(secret: &[u8], body: &[u8], header: Option<&str>) -> bool {
    let Some(hex) = header.and_then(|h| h.trim().strip_prefix("sha256=")) else {
        return false;
    };
    let Some(given) = crate::delivery::seal::unhex(hex) else {
        return false;
    };
    let Ok(mut mac) = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&given).is_ok()
}

/// The `sha256=<hex>` header GitHub would send for `body` (tests and tools).
pub fn sign(secret: &[u8], body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret)
        .expect("HMAC takes a key of any length");
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}

#[derive(Deserialize)]
struct Installation {
    id: i64,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct Envelope {
    installation: Option<Installation>,
    repository: Option<Repository>,
}

#[derive(Deserialize)]
struct Numbered {
    number: i64,
}

#[derive(Deserialize)]
struct PrEvent {
    number: Option<i64>,
    pull_request: Option<Numbered>,
}

/// A `pull_request` delivery as far as a patch reads it.
#[derive(Deserialize)]
struct PrPatchEvent {
    action: Option<String>,
    pull_request: Option<serde_json::Value>,
    #[serde(default)]
    changes: serde_json::Value,
}

#[derive(Deserialize)]
struct PrPayload {
    number: i64,
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default, with = "time::serde::rfc3339::option")]
    merged_at: Option<time::OffsetDateTime>,
    merge_commit_sha: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: time::OffsetDateTime,
    head: PrRef,
    base: PrRef,
}

#[derive(Deserialize)]
struct PrRef {
    #[serde(rename = "ref")]
    git_ref: String,
    sha: String,
}

/// The `PrFact` of a `pull_request` delivery whose action changes a field the engine
/// patches: closed (and merged), reopened, synchronize, ready and draft, a base edit, and
/// merge-queue entry and exit. `None` for any other action, or a payload without the full
/// pull request (it stays a hint only). Labels are not patched.
fn pr_fact(bytes: &[u8]) -> Option<PrFact> {
    let e: PrPatchEvent = serde_json::from_slice(bytes).ok()?;
    let queue = match e.action.as_deref()? {
        "closed" | "reopened" | "synchronize" | "ready_for_review" | "converted_to_draft" => None,
        "edited" if e.changes.get("base").is_some() => None,
        "enqueued" => Some(QueueMove::Entered),
        "dequeued" => Some(QueueMove::Left),
        _ => return None,
    };
    let p: PrPayload = serde_json::from_value(e.pull_request?).ok()?;
    let state = match (p.state.as_str(), p.merged) {
        (_, true) => CrState::Merged,
        ("open", false) => CrState::Open,
        ("closed", false) => CrState::Closed,
        _ => return None,
    };
    let merged = state == CrState::Merged;
    if merged && p.merged_at.is_none() {
        return None;
    }
    Some(PrFact {
        number: p.number,
        updated_at: p.updated_at,
        state,
        merged_at: p.merged_at.filter(|_| merged),
        merge_commit_sha: p.merge_commit_sha.filter(|_| merged),
        draft: p.draft,
        head_sha: p.head.sha,
        source_branch: p.head.git_ref,
        target_branch: p.base.git_ref,
        base_sha: p.base.sha,
        queue,
    })
}

#[derive(Deserialize)]
struct WithPr {
    pull_request: Numbered,
}

#[derive(Deserialize)]
struct IssueRef {
    number: i64,
    pull_request: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct IssueComment {
    issue: IssueRef,
}

#[derive(Deserialize)]
struct IssueEvent {
    issue: IssueRef,
}

#[derive(Deserialize)]
struct ProjectEvent {
    organization: Organization,
    projects_v2: ProjectRef,
    projects_v2_item: ProjectItemRef,
}

#[derive(Deserialize)]
struct Organization {
    login: String,
}

#[derive(Deserialize)]
struct ProjectRef {
    node_id: String,
}

#[derive(Deserialize)]
struct ProjectItemRef {
    node_id: String,
    content_url: Option<String>,
}

#[derive(Deserialize)]
struct ActionEvent {
    action: String,
}

/// Extract only issue identity from GitHub's API URL. The URL is payload data, so it is
/// never fetched or treated as canonical; service code re-reads the configured project/item.
fn project_issue(url: &str) -> Option<(String, String, i64)> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let parts: Vec<_> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    let repos = parts.iter().position(|part| *part == "repos")?;
    let owner = *parts.get(repos + 1)?;
    let name = *parts.get(repos + 2)?;
    if parts.get(repos + 3)? != &"issues" || repos + 5 != parts.len() {
        return None;
    }
    let number = parts[repos + 4].parse::<i64>().ok().filter(|n| *n > 0)?;
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some((
        owner.to_ascii_lowercase(),
        name.to_ascii_lowercase(),
        number,
    ))
}

#[derive(Deserialize)]
struct Checked {
    head_sha: String,
    /// A suite's branch (null for a fork's or a tag's).
    head_branch: Option<String>,
    /// A run's suite, which names its branch.
    check_suite: Option<SuiteBranch>,
    #[serde(default)]
    pull_requests: Vec<Numbered>,
    /// A check run's own fields (a suite has no name).
    name: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    details_url: Option<String>,
    html_url: Option<String>,
    app: Option<App>,
}

#[derive(Deserialize)]
struct SuiteBranch {
    head_branch: Option<String>,
}

#[derive(Deserialize)]
struct App {
    slug: Option<String>,
}

impl Checked {
    /// The `CheckFact` of a `check_run` (`run`) or `check_suite` delivery.
    fn fact(&self, run: bool) -> Option<CheckFact> {
        let check = if run {
            Some(Check {
                name: self.name.clone().filter(|n| !n.is_empty())?,
                source: self.app.as_ref().and_then(|a| a.slug.clone()),
                state: super::map::check_state(
                    Some(&self.status.as_deref()?.to_ascii_uppercase()),
                    self.conclusion
                        .as_deref()
                        .map(str::to_ascii_uppercase)
                        .as_deref(),
                ),
                required: false,
                url: self.details_url.clone().or_else(|| self.html_url.clone()),
            })
        } else {
            None
        };
        Some(CheckFact {
            head_sha: self.head_sha.clone(),
            numbers: self.pull_requests.iter().map(|p| p.number).collect(),
            check,
        })
    }
}

#[derive(Deserialize)]
struct CheckSuite {
    check_suite: Checked,
}

#[derive(Deserialize)]
struct CheckRun {
    check_run: Checked,
}

#[derive(Deserialize)]
struct Status {
    sha: String,
    context: Option<String>,
    state: Option<String>,
    target_url: Option<String>,
}

impl Status {
    /// A commit status as a check without a source, the way a full read lists it.
    fn fact(&self) -> Option<CheckFact> {
        Some(CheckFact {
            head_sha: self.sha.clone(),
            numbers: Vec::new(),
            check: Some(Check {
                name: self.context.clone().filter(|c| !c.is_empty())?,
                source: None,
                state: super::map::check_state(
                    None,
                    Some(&self.state.as_deref()?.to_ascii_uppercase()),
                ),
                required: false,
                url: self.target_url.clone(),
            }),
        })
    }
}

/// A `pull_request_review` delivery as far as a patch reads it.
#[derive(Deserialize)]
struct ReviewEvent {
    action: Option<String>,
    review: Option<ReviewPayload>,
    pull_request: Numbered,
}

#[derive(Deserialize)]
struct ReviewPayload {
    node_id: Option<String>,
    user: Option<User>,
    state: Option<String>,
    commit_id: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    submitted_at: Option<time::OffsetDateTime>,
    author_association: Option<String>,
}

#[derive(Deserialize)]
struct User {
    login: String,
    #[serde(rename = "type")]
    kind: Option<String>,
}

/// The `ReviewFact` of a `pull_request_review` delivery that submits, edits or dismisses a
/// review with a node id and a verdict; `None` otherwise (a hint only).
fn review_fact(bytes: &[u8]) -> Option<ReviewFact> {
    let e: ReviewEvent = serde_json::from_slice(bytes).ok()?;
    if !matches!(e.action.as_deref()?, "submitted" | "edited" | "dismissed") {
        return None;
    }
    let r = e.review?;
    let verdict = match r.state.as_deref()?.to_ascii_lowercase().as_str() {
        "approved" => Verdict::Approved,
        "changes_requested" => Verdict::ChangesRequested,
        "commented" => Verdict::Commented,
        "dismissed" => Verdict::Dismissed,
        _ => return None,
    };
    let (reviewer, access) = match &r.user {
        Some(u) => (
            Person {
                login: u.login.clone(),
                bot: u.kind.as_deref() == Some("Bot"),
            },
            super::map::access(r.author_association.as_deref()),
        ),
        None => (
            Person {
                login: crate::delivery::engine::model::GHOST_LOGIN.into(),
                bot: false,
            },
            crate::delivery::engine::model::Access::Unknown,
        ),
    };
    Some(ReviewFact {
        number: e.pull_request.number,
        id: r.node_id.filter(|i| !i.is_empty())?,
        reviewer,
        access,
        verdict,
        head_sha: r.commit_id,
        submitted_at: r.submitted_at,
    })
}

#[derive(Deserialize)]
struct Push {
    #[serde(rename = "ref")]
    git_ref: String,
    after: Option<String>,
    #[serde(default)]
    deleted: bool,
    sender: Option<User>,
}

#[derive(Deserialize)]
struct Create {
    ref_type: String,
}

#[derive(Deserialize)]
struct MergeGroupEvent {
    action: Option<String>,
    merge_group: MergeGroup,
    /// Why a group was destroyed (`merged`, `invalidated`, `dequeued`).
    reason: Option<String>,
}

#[derive(Deserialize)]
struct MergeGroup {
    head_ref: String,
    base_ref: String,
    head_sha: Option<String>,
}

/// The prefix of a merge group's head branch: `gh-readonly-queue/<base>/pr-<n>-<sha>`.
const QUEUE_REF_PREFIX: &str = "refs/heads/gh-readonly-queue/";

/// The PR a merge group's head branch was built for (the last PR of the group), from
/// `refs/heads/gh-readonly-queue/<base>/pr-<n>-<sha>`; `None` for any other shape.
fn queue_ref_pr(head_ref: &str) -> Option<i64> {
    let rest = head_ref.strip_prefix(QUEUE_REF_PREFIX)?;
    let tail = &rest[rest.rfind("/pr-")? + "/pr-".len()..];
    let digits = tail.split('-').next()?;
    digits.parse::<i64>().ok().filter(|n| *n > 0)
}

/// A serde error in words, without any of the body's text (serde quotes values).
fn parse_error(e: &serde_json::Error) -> WebhookError {
    let what = match e.classify() {
        serde_json::error::Category::Io => "unreadable",
        serde_json::error::Category::Syntax => "not JSON",
        serde_json::error::Category::Data => "a field is missing or has the wrong type",
        serde_json::error::Category::Eof => "cut short",
    };
    WebhookError::Parse(format!("{what} (line {}, column {})", e.line(), e.column()))
}

fn body<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, WebhookError> {
    serde_json::from_slice(bytes).map_err(|e| parse_error(&e))
}

/// Parses delivery `event` with `bytes` into neutral hints for repositories on `host` (the
/// forge host, `github.com` for the public API). Repository paths are lowercased, the way
/// the engine keys them.
pub fn parse(event: &str, bytes: &[u8], host: &str) -> Result<WebhookDelivery, WebhookError> {
    let event = event.trim();
    if event.is_empty() {
        return Err(WebhookError::MissingEvent);
    }
    let env: Envelope = body(bytes)?;
    let installation = env.installation.as_ref().map(|i| i.id.to_string());
    let done = |kind| {
        Ok(WebhookDelivery {
            event: event.to_string(),
            installation: installation.clone(),
            kind,
            facts: Vec::new(),
            default_branch: None,
        })
    };
    let mut facts = Vec::new();
    if matches!(event, "installation" | "installation_repositories") {
        return done(WebhookKind::Installations);
    }
    if event == "projects_v2_item" {
        if body::<ActionEvent>(bytes)?.action != "edited" {
            return done(WebhookKind::Ignored);
        }
        let e: ProjectEvent = body(bytes)?;
        let Some(content_url) = e.projects_v2_item.content_url.as_deref() else {
            return done(WebhookKind::Ignored);
        };
        let Some((owner, name, issue_number)) = project_issue(content_url) else {
            return done(WebhookKind::Ignored);
        };
        return done(WebhookKind::Hints {
            repo: ForgeRepo {
                forge: ForgeKind::Github,
                host: host.to_string(),
                path: format!("{owner}/{name}"),
            },
            hints: vec![WebhookHint::ProjectItem {
                organization: e.organization.login.to_ascii_lowercase(),
                project_node_id: e.projects_v2.node_id,
                item_node_id: e.projects_v2_item.node_id,
                issue_number,
            }],
        });
    }
    let hints: Vec<WebhookHint> = match event {
        "dependabot_alert" | "code_scanning_alert" => {
            #[derive(Deserialize)]
            struct AlertEvent {
                alert: AlertRow,
            }
            #[derive(Deserialize)]
            struct AlertRow {
                number: i64,
            }
            let number = body::<AlertEvent>(bytes)?.alert.number;
            let kind = if event == "dependabot_alert" {
                "dependabot"
            } else {
                "code_scanning"
            };
            vec![WebhookHint::Alert {
                kind: kind.into(),
                number,
            }]
        }
        "pull_request" => {
            let e: PrEvent = body(bytes)?;
            let n = e
                .number
                .or(e.pull_request.map(|p| p.number))
                .ok_or_else(|| WebhookError::Parse("a pull_request names no number".into()))?;
            facts.extend(pr_fact(bytes).filter(|f| f.number == n).map(Fact::Pr));
            vec![WebhookHint::Pr(n)]
        }
        "pull_request_review" | "pull_request_review_comment" | "pull_request_review_thread" => {
            let e: WithPr = body(bytes)?;
            if event == "pull_request_review" {
                facts.extend(
                    review_fact(bytes)
                        .filter(|f| f.number == e.pull_request.number)
                        .map(Fact::Review),
                );
            }
            vec![WebhookHint::Pr(e.pull_request.number)]
        }
        "issue_comment" => {
            let e: IssueComment = body(bytes)?;
            if e.issue.pull_request.is_none() {
                return done(WebhookKind::Ignored);
            }
            vec![WebhookHint::Pr(e.issue.number)]
        }
        "issues" => {
            let action = body::<ActionEvent>(bytes)?.action;
            if !matches!(
                action.as_str(),
                "labeled" | "unlabeled" | "opened" | "edited" | "closed" | "reopened"
            ) {
                return done(WebhookKind::Ignored);
            }
            let e: IssueEvent = body(bytes)?;
            if e.issue.pull_request.is_some() {
                return done(WebhookKind::Ignored);
            }
            vec![WebhookHint::Issue(e.issue.number)]
        }
        "check_suite" | "check_run" => {
            let c = if event == "check_suite" {
                body::<CheckSuite>(bytes)?.check_suite
            } else {
                body::<CheckRun>(bytes)?.check_run
            };
            facts.extend(c.fact(event == "check_run").map(Fact::Check));
            let branch = c
                .head_branch
                .clone()
                .or_else(|| c.check_suite.as_ref().and_then(|s| s.head_branch.clone()));
            let default = env
                .repository
                .as_ref()
                .and_then(|r| r.default_branch.as_deref());
            let finished = c.status.as_deref() == Some("completed");
            let mut hints = vec![WebhookHint::Head(c.head_sha)];
            if let Some(branch) = branch.filter(|b| finished && Some(b.as_str()) == default) {
                hints.push(WebhookHint::DefaultBranchChecks(branch));
            }
            hints.extend(
                c.pull_requests
                    .into_iter()
                    .map(|p| WebhookHint::Pr(p.number)),
            );
            hints
        }
        "status" => {
            let st: Status = body(bytes)?;
            facts.extend(st.fact().map(Fact::Check));
            vec![WebhookHint::Head(st.sha)]
        }
        "push" => {
            let p: Push = body(bytes)?;
            if let Some(branch) = p.git_ref.strip_prefix("refs/heads/") {
                let mut hints = vec![WebhookHint::Branch(branch.to_string())];
                if let Some(after) = p.after.filter(|a| !p.deleted && a != NULL_SHA) {
                    hints.push(WebhookHint::Head(after.clone()));
                    facts.push(Fact::Push(PushFact {
                        branch: branch.to_string(),
                        after,
                        sender_login: p.sender.as_ref().map(|s| s.login.clone()),
                        sender_kind: p.sender.as_ref().and_then(|s| s.kind.clone()),
                    }));
                }
                hints
            } else if p.git_ref.starts_with("refs/tags/") {
                vec![WebhookHint::Releases]
            } else {
                return done(WebhookKind::Ignored);
            }
        }
        "create" => {
            if body::<Create>(bytes)?.ref_type != "tag" {
                return done(WebhookKind::Ignored);
            }
            vec![WebhookHint::Releases]
        }
        "release" | "deployment_status" => vec![WebhookHint::Releases],
        // A merge group was formed (`checks_requested`) or destroyed (merged, invalidated
        // or dequeued): re-read the PRs queued into its base, and the PR its head branch
        // names, so a dequeue is seen in seconds.
        "merge_group" => {
            let e: MergeGroupEvent = body(bytes)?;
            if !matches!(e.action.as_deref(), Some("checks_requested" | "destroyed")) {
                return done(WebhookKind::Ignored);
            }
            let g = e.merge_group;
            let base = g
                .base_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(&g.base_ref);
            if base.is_empty() {
                return Err(WebhookError::Parse(
                    "a merge_group names no base branch".into(),
                ));
            }
            let mut hints = vec![WebhookHint::Queue(base.to_string())];
            if let Some(n) = queue_ref_pr(&g.head_ref) {
                let change = match (e.action.as_deref(), e.reason.as_deref()) {
                    (Some("checks_requested"), _) => GroupChange::ChecksRequested,
                    (_, Some("merged")) => GroupChange::Merged,
                    (_, Some("dequeued")) => GroupChange::Dequeued,
                    _ => GroupChange::Invalidated,
                };
                facts.push(Fact::Group(GroupFact {
                    number: n,
                    change,
                    head_sha: g.head_sha.clone(),
                }));
                hints.push(WebhookHint::Pr(n));
            }
            hints
        }
        _ => return done(WebhookKind::Ignored),
    };
    let repo = env
        .repository
        .ok_or_else(|| WebhookError::Parse(format!("a {event} names no repository")))?;
    let mut d = done(WebhookKind::Hints {
        repo: ForgeRepo {
            forge: ForgeKind::Github,
            host: host.to_string(),
            path: repo.full_name.to_ascii_lowercase(),
        },
        hints,
    })?;
    d.facts = facts;
    d.default_branch = repo.default_branch;
    Ok(d)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::delivery::engine::model::CheckState;

    const HOST: &str = "github.com";

    fn p(event: &str, v: serde_json::Value) -> Result<WebhookDelivery, WebhookError> {
        parse(event, &serde_json::to_vec(&v).unwrap(), HOST)
    }

    fn hints(event: &str, v: serde_json::Value) -> Vec<WebhookHint> {
        match p(event, v).unwrap().kind {
            WebhookKind::Hints { repo, hints } => {
                assert_eq!(repo.path, "acme/web");
                assert_eq!(repo.host, HOST);
                hints
            }
            other => panic!("{other:?}"),
        }
    }

    fn repo() -> serde_json::Value {
        json!({ "full_name": "Acme/Web" })
    }

    #[test]
    fn signature_round_trip() {
        let body = br#"{"zen":"hi"}"#;
        let good = sign(b"s3cret", body);
        assert!(verify_signature(b"s3cret", body, Some(&good)));
        assert!(!verify_signature(
            b"s3cret",
            br#"{"zen":"ho"}"#,
            Some(&good)
        ));
        assert!(!verify_signature(b"other", body, Some(&good)));
        assert!(!verify_signature(
            b"s3cret",
            body,
            Some(good.trim_start_matches("sha256="))
        ));
        assert!(!verify_signature(b"s3cret", body, Some("sha256=abc")));
        assert!(!verify_signature(b"s3cret", body, Some("sha256=zz")));
        assert!(!verify_signature(b"s3cret", body, None));
    }

    #[test]
    fn pull_request_is_pr_hint() {
        assert_eq!(
            hints(
                "pull_request",
                json!({ "action": "opened", "number": 7, "repository": repo() })
            ),
            vec![WebhookHint::Pr(7)]
        );
    }

    #[test]
    fn pull_request_payloads_yield_facts() {
        let full = |action: &str, merged: bool| {
            json!({ "action": action, "number": 7, "repository": repo(),
                "changes": { "base": { "ref": { "from": "dev" } } },
                "pull_request": { "number": 7, "state": "closed", "merged": merged,
                    "merged_at": "2026-12-09T10:00:00Z", "merge_commit_sha": "m1",
                    "draft": false, "updated_at": "2026-12-09T10:00:01Z",
                    "head": { "ref": "feat", "sha": "aaa" },
                    "base": { "ref": "main", "sha": "bbb" } } })
        };
        let facts = |v| -> Vec<PrFact> {
            p("pull_request", v)
                .unwrap()
                .facts
                .into_iter()
                .filter_map(|f| match f {
                    Fact::Pr(f) => Some(f),
                    _ => None,
                })
                .collect()
        };
        let f = facts(full("closed", true));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].state, CrState::Merged);
        assert_eq!(f[0].merge_commit_sha.as_deref(), Some("m1"));
        let f = facts(full("closed", false));
        assert_eq!(
            (f[0].state, f[0].merged_at.is_none()),
            (CrState::Closed, true)
        );
        assert_eq!(
            facts(full("dequeued", false))[0].queue,
            Some(QueueMove::Left)
        );
        assert_eq!(
            facts(full("enqueued", false))[0].queue,
            Some(QueueMove::Entered)
        );
        assert_eq!(facts(full("edited", false)).len(), 1, "a base edit");
        let mut title = full("edited", false);
        title["changes"] = json!({ "title": { "from": "x" } });
        assert!(facts(title).is_empty(), "a title edit is a hint only");
        assert!(
            facts(full("labeled", false)).is_empty(),
            "labels are deferred"
        );
        // No full pull request (or a bad one): a hint, no fact.
        assert!(facts(json!({ "action": "closed", "number": 7, "repository": repo() })).is_empty());
        let mut bad = full("closed", false);
        bad["pull_request"]["updated_at"] = json!("yesterday");
        assert!(facts(bad).is_empty());
    }

    #[test]
    fn review_events_are_pr_hints() {
        for e in [
            "pull_request_review",
            "pull_request_review_comment",
            "pull_request_review_thread",
        ] {
            assert_eq!(
                hints(
                    e,
                    json!({ "pull_request": { "number": 3 }, "repository": repo() })
                ),
                vec![WebhookHint::Pr(3)],
                "{e}"
            );
        }
    }

    #[test]
    fn issue_comment_only_on_prs() {
        assert_eq!(
            hints(
                "issue_comment",
                json!({ "issue": { "number": 4, "pull_request": { "url": "x" } }, "repository": repo() })
            ),
            vec![WebhookHint::Pr(4)]
        );
        let plain = p(
            "issue_comment",
            json!({ "issue": { "number": 4 }, "repository": repo() }),
        )
        .unwrap();
        assert_eq!(plain.kind, WebhookKind::Ignored);
    }

    #[test]
    fn issue_lifecycle_events_emit_only_identity_hints() {
        for action in [
            "labeled",
            "unlabeled",
            "opened",
            "edited",
            "closed",
            "reopened",
        ] {
            let d = p(
                "issues",
                json!({ "action": action, "issue": { "number": 19,
                    "title": "untrusted title", "body": "untrusted body",
                    "labels": [{ "name": "task-source" }] }, "repository": repo() }),
            )
            .unwrap();
            assert_eq!(
                d.kind,
                WebhookKind::Hints {
                    repo: ForgeRepo {
                        forge: ForgeKind::Github,
                        host: HOST.into(),
                        path: "acme/web".into(),
                    },
                    hints: vec![WebhookHint::Issue(19)],
                },
                "{action}"
            );
            assert!(d.facts.is_empty());
        }
        assert_eq!(
            p(
                "issues",
                json!({ "action": "deleted", "issue": { "number": 19 }, "repository": repo() })
            )
            .unwrap()
            .kind,
            WebhookKind::Ignored
        );
        assert_eq!(
            p(
                "issues",
                json!({ "action": "labeled", "issue": { "number": 19,
                    "pull_request": { "url": "https://github.com/acme/web/pull/19" } },
                    "repository": repo() })
            )
            .unwrap()
            .kind,
            WebhookKind::Ignored
        );
    }

    #[test]
    fn projects_v2_item_edit_preserves_org_repo_and_item_identity() {
        let d = p(
            "projects_v2_item",
            json!({ "action": "edited", "organization": { "login": "Acme" },
                "projects_v2": { "node_id": "PVT_kwDOProject" },
                "projects_v2_item": { "node_id": "PVTI_item", "content_url":
                    "https://api.github.com/repos/Acme/Web/issues/19", "status": "Todo",
                    "title": "untrusted title", "body": "untrusted body" } }),
        )
        .unwrap();
        assert_eq!(
            d.kind,
            WebhookKind::Hints {
                repo: ForgeRepo {
                    forge: ForgeKind::Github,
                    host: HOST.into(),
                    path: "acme/web".into(),
                },
                hints: vec![WebhookHint::ProjectItem {
                    organization: "acme".into(),
                    project_node_id: "PVT_kwDOProject".into(),
                    item_node_id: "PVTI_item".into(),
                    issue_number: 19,
                }],
            }
        );
        assert!(d.facts.is_empty());
        assert_eq!(
            p(
                "projects_v2_item",
                json!({ "action": "created", "organization": { "login": "Acme" },
                    "projects_v2": { "node_id": "PVT" },
                    "projects_v2_item": { "node_id": "PVTI", "content_url":
                        "https://api.github.com/repos/Acme/Web/issues/19" } }),
            )
            .unwrap()
            .kind,
            WebhookKind::Ignored
        );
        assert_eq!(
            p(
                "projects_v2_item",
                json!({ "action": "edited", "organization": { "login": "Acme" },
                    "projects_v2": { "node_id": "PVT" },
                    "projects_v2_item": { "node_id": "PVTI", "content_url":
                        "https://api.github.com/repos/Acme/Web/pulls/19" } }),
            )
            .unwrap()
            .kind,
            WebhookKind::Ignored
        );
    }

    #[test]
    fn check_run_and_suite_give_head_and_prs() {
        let run = json!({ "check_run": { "head_sha": "abc", "pull_requests": [{ "number": 5 }] },
                          "repository": repo() });
        assert_eq!(
            hints("check_run", run),
            vec![WebhookHint::Head("abc".into()), WebhookHint::Pr(5)]
        );
        let suite = json!({ "check_suite": { "head_sha": "def" }, "repository": repo() });
        assert_eq!(
            hints("check_suite", suite),
            vec![WebhookHint::Head("def".into())]
        );
    }

    #[test]
    fn a_finished_check_on_the_default_branch_hints_its_branch() {
        let repo = json!({ "full_name": "Acme/Web", "default_branch": "main" });
        let suite = json!({ "check_suite": { "head_sha": "def", "head_branch": "main",
                                             "status": "completed" },
                            "repository": repo });
        assert_eq!(
            hints("check_suite", suite),
            vec![
                WebhookHint::Head("def".into()),
                WebhookHint::DefaultBranchChecks("main".into())
            ]
        );
        let run = json!({ "check_run": { "head_sha": "abc", "name": "ci", "status": "completed",
                                         "conclusion": "failure",
                                         "check_suite": { "head_branch": "main" } },
                          "repository": repo });
        assert!(hints("check_run", run).contains(&WebhookHint::DefaultBranchChecks("main".into())));
        // Still running, or on another branch: no hint.
        for (branch, status) in [("main", "in_progress"), ("feature", "completed")] {
            let suite = json!({ "check_suite": { "head_sha": "def", "head_branch": branch,
                                                 "status": status },
                                "repository": repo });
            assert_eq!(
                hints("check_suite", suite),
                vec![WebhookHint::Head("def".into())]
            );
        }
    }

    #[test]
    fn security_alert_events_hint_the_alert_kind_and_number() {
        for (event, kind) in [
            ("dependabot_alert", "dependabot"),
            ("code_scanning_alert", "code_scanning"),
        ] {
            let delivery = p(
                event,
                json!({"action": "created", "alert": {"number": 17}, "repository": repo()}),
            )
            .unwrap();
            assert_eq!(
                delivery.kind,
                WebhookKind::Hints {
                    repo: ForgeRepo {
                        forge: ForgeKind::Github,
                        host: HOST.into(),
                        path: "acme/web".into(),
                    },
                    hints: vec![WebhookHint::Alert {
                        kind: kind.into(),
                        number: 17,
                    }],
                }
            );
        }
    }

    #[test]
    fn status_gives_head() {
        assert_eq!(
            hints("status", json!({ "sha": "abc", "repository": repo() })),
            vec![WebhookHint::Head("abc".into())]
        );
    }

    #[test]
    fn a_push_names_the_default_branch() {
        let repo = json!({ "full_name": "Acme/Web", "default_branch": "main" });
        let d = p(
            "push",
            json!({ "ref": "refs/heads/main", "after": "abc", "repository": repo }),
        )
        .unwrap();
        assert_eq!(d.default_branch.as_deref(), Some("main"));
        let d = p(
            "push",
            json!({ "ref": "refs/heads/main", "after": "abc", "repository": super::tests::repo() }),
        )
        .unwrap();
        assert_eq!(d.default_branch, None);
    }

    #[test]
    fn push_to_branch_and_tag() {
        assert_eq!(
            hints(
                "push",
                json!({ "ref": "refs/heads/feat/x", "after": "abc", "repository": repo() })
            ),
            vec![
                WebhookHint::Branch("feat/x".into()),
                WebhookHint::Head("abc".into())
            ]
        );
        assert_eq!(
            hints(
                "push",
                json!({ "ref": "refs/heads/gone", "after": NULL_SHA, "deleted": true, "repository": repo() })
            ),
            vec![WebhookHint::Branch("gone".into())]
        );
        assert_eq!(
            hints(
                "push",
                json!({ "ref": "refs/tags/v1.0.0", "after": "abc", "repository": repo() })
            ),
            vec![WebhookHint::Releases]
        );
    }

    #[test]
    fn push_fact_preserves_verified_sender_and_exact_head() {
        let delivery = p(
            "push",
            json!({
                "ref": "refs/heads/feat/axl-12345678",
                "after": "abc123",
                "sender": {"login": "octocat", "type": "User"},
                "repository": repo()
            }),
        )
        .unwrap();
        assert!(matches!(
            delivery.facts.as_slice(),
            [Fact::Push(f)] if f.branch == "feat/axl-12345678"
                && f.after == "abc123"
                && f.sender_login.as_deref() == Some("octocat")
                && f.sender_kind.as_deref() == Some("User")
        ));

        let bot = p(
            "push",
            json!({
                "ref": "refs/heads/feat/axl-12345678",
                "after": "def456",
                "sender": {"login": "axle[bot]", "type": "Bot"},
                "repository": repo()
            }),
        )
        .unwrap();
        assert!(matches!(
            bot.facts.as_slice(),
            [Fact::Push(f)] if f.sender_kind.as_deref() == Some("Bot")
        ));
    }

    #[test]
    fn release_create_tag_deployment_status_are_releases() {
        for e in ["release", "deployment_status"] {
            assert_eq!(
                hints(e, json!({ "action": "published", "repository": repo() })),
                vec![WebhookHint::Releases]
            );
        }
        assert_eq!(
            hints("create", json!({ "ref_type": "tag", "repository": repo() })),
            vec![WebhookHint::Releases]
        );
        assert_eq!(
            p(
                "create",
                json!({ "ref_type": "branch", "repository": repo() })
            )
            .unwrap()
            .kind,
            WebhookKind::Ignored
        );
    }

    #[test]
    fn installation_events_sync() {
        for e in ["installation", "installation_repositories"] {
            let d = p(
                e,
                json!({ "action": "created", "installation": { "id": 9 } }),
            )
            .unwrap();
            assert_eq!(d.kind, WebhookKind::Installations);
            assert_eq!(d.installation.as_deref(), Some("9"));
        }
    }

    #[test]
    fn ping_and_unknown_are_ignored() {
        for e in ["ping", "star", "workflow_job"] {
            let d = p(e, json!({ "zen": "hi", "repository": repo() })).unwrap();
            assert_eq!(d.kind, WebhookKind::Ignored, "{e}");
            assert_eq!(d.event, e);
        }
    }

    #[test]
    fn installation_id_is_read() {
        let d = p(
            "pull_request",
            json!({ "number": 1, "installation": { "id": 77 }, "repository": repo() }),
        )
        .unwrap();
        assert_eq!(d.installation.as_deref(), Some("77"));
        let d = p("pull_request", json!({ "number": 1, "repository": repo() })).unwrap();
        assert_eq!(d.installation, None);
    }

    #[test]
    fn wrong_shape_is_parse_error() {
        assert!(matches!(
            p("pull_request", json!({ "repository": repo() })),
            Err(WebhookError::Parse(_))
        ));
        assert!(matches!(
            p("push", json!({ "after": "x", "repository": repo() })),
            Err(WebhookError::Parse(_))
        ));
        assert!(matches!(
            p("status", json!({ "sha": "abc" })),
            Err(WebhookError::Parse(_))
        ));
        assert!(matches!(
            parse("push", b"not json", HOST),
            Err(WebhookError::Parse(_))
        ));
        assert_eq!(p("", json!({})).unwrap_err(), WebhookError::MissingEvent);
        // No body text leaks into the error.
        let e = p(
            "pull_request",
            json!({ "number": "SECRET-VALUE", "repository": repo() }),
        )
        .unwrap_err();
        assert!(!e.to_string().contains("SECRET"), "{e}");
    }

    /// Recorded `merge_group` payloads (GitHub's shape, `tests/fixtures/github`).
    fn fixture(name: &str) -> serde_json::Value {
        let path = format!(
            "{}/tests/fixtures/github/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn merge_group_rereads_the_queue_and_its_pr() {
        for f in [
            "merge_group_checks_requested.json",
            "merge_group_destroyed.json",
        ] {
            let d = p("merge_group", fixture(f)).unwrap();
            assert_eq!(d.installation.as_deref(), Some("77"), "{f}");
            assert_eq!(
                hints("merge_group", fixture(f)),
                vec![WebhookHint::Queue("main".into()), WebhookHint::Pr(7)],
                "{f}"
            );
        }
    }

    #[test]
    fn merge_group_other_actions_are_ignored() {
        let mut v = fixture("merge_group_checks_requested.json");
        v["action"] = json!("something_new");
        assert_eq!(p("merge_group", v).unwrap().kind, WebhookKind::Ignored);
    }

    #[test]
    fn merge_group_base_may_hold_slashes_and_the_ref_may_be_odd() {
        let mut v = fixture("merge_group_destroyed.json");
        v["merge_group"]["base_ref"] = json!("refs/heads/release/1.4");
        v["merge_group"]["head_ref"] =
            json!("refs/heads/gh-readonly-queue/release/1.4/pr-123-abcdef0123");
        assert_eq!(
            hints("merge_group", v.clone()),
            vec![
                WebhookHint::Queue("release/1.4".into()),
                WebhookHint::Pr(123)
            ]
        );
        // A head branch of another shape names no PR: the queue hint alone.
        v["merge_group"]["head_ref"] = json!("refs/heads/some-branch");
        assert_eq!(
            hints("merge_group", v),
            vec![WebhookHint::Queue("release/1.4".into())]
        );
        assert_eq!(
            queue_ref_pr("refs/heads/gh-readonly-queue/main/pr-0-ab"),
            None
        );
        assert_eq!(
            queue_ref_pr("refs/heads/gh-readonly-queue/main/pr-x-ab"),
            None
        );
        assert_eq!(
            queue_ref_pr("refs/heads/gh-readonly-queue/main/pr-42-ab"),
            Some(42)
        );
    }

    #[test]
    fn merge_group_without_its_group_is_a_parse_error() {
        assert!(matches!(
            p(
                "merge_group",
                json!({ "action": "destroyed", "repository": repo() })
            ),
            Err(WebhookError::Parse(_))
        ));
        let mut v = fixture("merge_group_destroyed.json");
        v["merge_group"]["base_ref"] = json!("refs/heads/");
        assert!(matches!(p("merge_group", v), Err(WebhookError::Parse(_))));
    }

    #[test]
    fn check_payloads_yield_check_facts() {
        let run = json!({ "check_run": { "head_sha": "abc", "name": "ci", "status": "completed",
            "conclusion": "failure", "details_url": "https://x/1", "app": { "slug": "github-actions" },
            "pull_requests": [{ "number": 5 }] }, "repository": repo() });
        let d = p("check_run", run).unwrap();
        let Fact::Check(f) = &d.facts[0] else {
            panic!()
        };
        assert_eq!((f.head_sha.as_str(), f.numbers.clone()), ("abc", vec![5]));
        let c = f.check.as_ref().unwrap();
        assert_eq!(
            (c.name.as_str(), c.source.as_deref(), c.state),
            ("ci", Some("github-actions"), CheckState::Failing)
        );
        let running = json!({ "check_run": { "head_sha": "abc", "name": "ci",
            "status": "in_progress" }, "repository": repo() });
        let Fact::Check(f) = &p("check_run", running).unwrap().facts[0] else {
            panic!()
        };
        assert_eq!(f.check.as_ref().unwrap().state, CheckState::Pending);
        // A suite names no check.
        let suite = json!({ "check_suite": { "head_sha": "def" }, "repository": repo() });
        let Fact::Check(f) = &p("check_suite", suite).unwrap().facts[0] else {
            panic!()
        };
        assert!(f.check.is_none());
        // A commit status: its context, no source, no PRs named.
        let st = json!({ "sha": "abc", "context": "ci/legacy", "state": "success",
            "target_url": "https://x/2", "repository": repo() });
        let Fact::Check(f) = &p("status", st).unwrap().facts[0] else {
            panic!()
        };
        assert!(f.numbers.is_empty());
        let c = f.check.as_ref().unwrap();
        assert_eq!(
            (c.name.as_str(), c.source.clone(), c.state),
            ("ci/legacy", None, CheckState::Passing)
        );
        // A run without a name or status is a hint only.
        let bare = json!({ "check_run": { "head_sha": "abc" }, "repository": repo() });
        assert!(p("check_run", bare).unwrap().facts.is_empty());
    }

    #[test]
    fn review_payloads_yield_review_facts() {
        let v = |action: &str, state: &str| {
            json!({ "action": action, "repository": repo(),
            "pull_request": { "number": 3 },
            "review": { "node_id": "PRR_1", "state": state, "commit_id": "abc",
                "submitted_at": "2026-12-09T10:00:00Z", "author_association": "MEMBER",
                "user": { "login": "rev", "type": "User" } } })
        };
        let d = p("pull_request_review", v("submitted", "approved")).unwrap();
        let Fact::Review(r) = &d.facts[0] else {
            panic!()
        };
        assert_eq!(
            (r.number, r.id.as_str(), r.verdict),
            (3, "PRR_1", Verdict::Approved)
        );
        assert_eq!(r.access, crate::delivery::engine::model::Access::Member);
        let d = p("pull_request_review", v("dismissed", "dismissed")).unwrap();
        assert!(matches!(&d.facts[0], Fact::Review(r) if r.verdict == Verdict::Dismissed));
        assert!(
            p("pull_request_review", v("submitted", "pending"))
                .unwrap()
                .facts
                .is_empty()
        );
        assert!(
            p("pull_request_review_comment", v("submitted", "approved"))
                .unwrap()
                .facts
                .is_empty(),
            "a review comment is a hint only"
        );
    }

    #[test]
    fn merge_group_payloads_yield_group_facts() {
        let change = |v: serde_json::Value| match &p("merge_group", v).unwrap().facts[..] {
            [Fact::Group(g)] => (g.number, g.change),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            change(fixture("merge_group_checks_requested.json")),
            (7, GroupChange::ChecksRequested)
        );
        let mut v = fixture("merge_group_destroyed.json");
        assert_eq!(change(v.clone()), (7, GroupChange::Dequeued));
        v["reason"] = json!("merged");
        assert_eq!(change(v.clone()), (7, GroupChange::Merged));
        v["reason"] = json!("invalidated");
        assert_eq!(change(v.clone()), (7, GroupChange::Invalidated));
        v["merge_group"]["head_ref"] = json!("refs/heads/some-branch");
        assert!(p("merge_group", v).unwrap().facts.is_empty(), "no PR named");
    }
}
