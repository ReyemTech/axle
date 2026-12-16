//! GitHub webhooks: the `X-Hub-Signature-256` check and the events the engine cares about,
//! parsed into neutral hints (`engine::webhook`). Nothing here reads or writes the store.

use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::delivery::engine::model::{CrState, ForgeKind, ForgeRepo};
use crate::delivery::engine::webhook::{
    PrFact, QueueMove, WebhookDelivery, WebhookError, WebhookHint, WebhookKind,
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
struct Checked {
    head_sha: String,
    #[serde(default)]
    pull_requests: Vec<Numbered>,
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
}

#[derive(Deserialize)]
struct Push {
    #[serde(rename = "ref")]
    git_ref: String,
    after: Option<String>,
    #[serde(default)]
    deleted: bool,
}

#[derive(Deserialize)]
struct Create {
    ref_type: String,
}

#[derive(Deserialize)]
struct MergeGroupEvent {
    action: Option<String>,
    merge_group: MergeGroup,
}

#[derive(Deserialize)]
struct MergeGroup {
    head_ref: String,
    base_ref: String,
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
        })
    };
    let mut facts = Vec::new();
    if matches!(event, "installation" | "installation_repositories") {
        return done(WebhookKind::Installations);
    }
    let hints: Vec<WebhookHint> = match event {
        "pull_request" => {
            let e: PrEvent = body(bytes)?;
            let n = e
                .number
                .or(e.pull_request.map(|p| p.number))
                .ok_or_else(|| WebhookError::Parse("a pull_request names no number".into()))?;
            facts.extend(pr_fact(bytes).filter(|f| f.number == n));
            vec![WebhookHint::Pr(n)]
        }
        "pull_request_review" | "pull_request_review_comment" | "pull_request_review_thread" => {
            let e: WithPr = body(bytes)?;
            vec![WebhookHint::Pr(e.pull_request.number)]
        }
        "issue_comment" => {
            let e: IssueComment = body(bytes)?;
            if e.issue.pull_request.is_none() {
                return done(WebhookKind::Ignored);
            }
            vec![WebhookHint::Pr(e.issue.number)]
        }
        "check_suite" | "check_run" => {
            let c = if event == "check_suite" {
                body::<CheckSuite>(bytes)?.check_suite
            } else {
                body::<CheckRun>(bytes)?.check_run
            };
            let mut hints = vec![WebhookHint::Head(c.head_sha)];
            hints.extend(
                c.pull_requests
                    .into_iter()
                    .map(|p| WebhookHint::Pr(p.number)),
            );
            hints
        }
        "status" => vec![WebhookHint::Head(body::<Status>(bytes)?.sha)],
        "push" => {
            let p: Push = body(bytes)?;
            if let Some(branch) = p.git_ref.strip_prefix("refs/heads/") {
                let mut hints = vec![WebhookHint::Branch(branch.to_string())];
                if let Some(after) = p.after.filter(|a| !p.deleted && a != NULL_SHA) {
                    hints.push(WebhookHint::Head(after));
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
            hints.extend(queue_ref_pr(&g.head_ref).map(WebhookHint::Pr));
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
    Ok(d)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
        let facts = |v| p("pull_request", v).unwrap().facts;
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
    fn status_gives_head() {
        assert_eq!(
            hints("status", json!({ "sha": "abc", "repository": repo() })),
            vec![WebhookHint::Head("abc".into())]
        );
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
}
