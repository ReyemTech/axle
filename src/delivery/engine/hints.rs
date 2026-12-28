//! Webhook hints to work: the engine's side of a webhook (call 10). Heads and branches are
//! resolved to change requests from the stored snapshots; what cannot be resolved falls back
//! to the repository item, which reads every open change request.

use std::collections::BTreeSet;

use time::OffsetDateTime;

use super::model::ForgeRepo;
use super::queue::repo_tracked;
use super::webhook::WebhookHint;
use crate::store::{NewEngineWork, REPO_WORK, Store, StoreResult, WorkOrigin, WorkReason};

/// What `enqueue_hints` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct HintReport {
    /// Work items enqueued (or nudged forward).
    pub enqueued: usize,
    /// Whether the reconcile reads this repository; nothing is enqueued when it does not.
    pub tracked: bool,
}

/// Enqueues `hints` for `repo` as `Nudge` work from a webhook (`detail`: its event and
/// delivery id), once per change request:
/// - `Pr(n)` → `n`;
/// - `Head(sha)` → every stored change request whose head is `sha`;
/// - `Branch(b)` → every stored open change request from or into `b`;
/// - `Releases` → the repository item;
/// - `Queue(base)` → every stored open change request into `base` whose snapshot shows it
///   in the merge queue.
///
/// A `Head` or `Branch` that matches nothing enqueues the repository item; so does a
/// `Queue` that matches nothing when no `Pr` hint came with it (a merge group names the PR
/// it was built for, so that one is read anyway). A repository the
/// reconcile does not read (`qualifying_repos`, checked by `repo_tracked`) gets nothing.
pub async fn enqueue_hints(
    store: &dyn Store,
    repo: &ForgeRepo,
    hints: &[WebhookHint],
    detail: Option<&str>,
    now: OffsetDateTime,
) -> StoreResult<HintReport> {
    if !repo_tracked(store, repo, now).await? {
        return Ok(HintReport::default());
    }
    let needs_snapshots = hints.iter().any(|h| {
        matches!(
            h,
            WebhookHint::Head(_) | WebhookHint::Branch(_) | WebhookHint::Queue(_)
        )
    });
    let named_pr = hints
        .iter()
        .any(|h| matches!(h, WebhookHint::Pr(n) if *n > 0));
    let stored = if needs_snapshots {
        store
            .repo_pr_snapshots(repo.forge.as_str(), &repo.host, &repo.path)
            .await?
    } else {
        Vec::new()
    };
    let branch_of = |s: &crate::store::StoredSnapshot, field: &str| {
        s.snapshot
            .pointer(&format!("/change/{field}"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let mut numbers: BTreeSet<i64> = BTreeSet::new();
    for hint in hints {
        match hint {
            WebhookHint::Pr(n) if *n > 0 => {
                numbers.insert(*n);
            }
            WebhookHint::Pr(_) | WebhookHint::Releases => {
                numbers.insert(REPO_WORK);
            }
            // Task-source hints are consumed by the source reconcile path. Until that path
            // runs, keep the existing engine behavior scoped to a repository refresh and
            // never confuse an issue number with a pull request number.
            // The head hint beside it covers the engine's side.
            WebhookHint::DefaultBranchChecks(_) => {}
            WebhookHint::Alert { .. } => {}
            WebhookHint::Issue(_) | WebhookHint::ProjectItem { .. } => {
                numbers.insert(REPO_WORK);
            }
            WebhookHint::Head(sha) => {
                let matched: Vec<i64> = stored
                    .iter()
                    .filter(|s| s.head_sha.eq_ignore_ascii_case(sha))
                    .map(|s| s.key.number)
                    .collect();
                if matched.is_empty() {
                    numbers.insert(REPO_WORK);
                }
                numbers.extend(matched);
            }
            WebhookHint::Branch(b) => {
                let matched: Vec<i64> = stored
                    .iter()
                    .filter(|s| s.state == "open")
                    .filter(|s| {
                        branch_of(s, "source_branch").as_deref() == Some(b.as_str())
                            || branch_of(s, "target_branch").as_deref() == Some(b.as_str())
                    })
                    .map(|s| s.key.number)
                    .collect();
                if matched.is_empty() {
                    numbers.insert(REPO_WORK);
                }
                numbers.extend(matched);
            }
            WebhookHint::Queue(base) => {
                let matched: Vec<i64> = stored
                    .iter()
                    .filter(|s| s.state == "open")
                    .filter(|s| branch_of(s, "target_branch").as_deref() == Some(base.as_str()))
                    .filter(|s| {
                        s.snapshot
                            .pointer("/merge_queue/entry")
                            .is_some_and(|e| !e.is_null())
                    })
                    .map(|s| s.key.number)
                    .collect();
                if matched.is_empty() && !named_pr {
                    numbers.insert(REPO_WORK);
                }
                numbers.extend(matched);
            }
        }
    }
    for number in &numbers {
        let key = repo.key(*number);
        store
            .enqueue_engine_work(&NewEngineWork {
                key: &key,
                reason: WorkReason::Nudge,
                origin: WorkOrigin::Webhook,
                origin_detail: detail,
                not_before: now,
                now,
            })
            .await?;
    }
    Ok(HintReport {
        enqueued: numbers.len(),
        tracked: true,
    })
}
