//! The engine's work queue triggers: which repos to read, the retry policy for a failed item,
//! and the reconcile and nudge enqueues.

use std::collections::{BTreeSet, HashSet};
use std::str::FromStr;

use time::OffsetDateTime;

use super::compare::SETTLED_FOLLOW;
use super::forge::ObserveError;
use super::model::{ForgeKind, ForgeRepo};
use crate::delivery::links::RepoRef;
use crate::domain::ProjectId;
use crate::store::{
    EngineWork, NewEngineWork, PrKey, REPO_WORK, Store, StoreResult, WorkOrigin, WorkReason,
};

/// How long a worker holds a claimed item.
pub const WORK_LEASE: time::Duration = time::Duration::minutes(5);

/// When to try a failed item again. The limit classes wait for the forge's own time;
/// credential and lookup problems wait `max(reconcile, 15 min)`; the rest back off
/// exponentially from 60 s, capped at 30 min.
pub fn retry_at(
    err: &ObserveError,
    attempts: i64,
    now: OffsetDateTime,
    reconcile: time::Duration,
) -> OffsetDateTime {
    if let Some(until) = err.until() {
        return until;
    }
    match err {
        ObserveError::Credential {
            class: "token_mint_failed" | "credentials_unavailable",
            ..
        } => backoff(attempts, now),
        ObserveError::MissingPermission { .. }
        | ObserveError::InvalidCredential { .. }
        | ObserveError::Credential { .. }
        | ObserveError::NotFound
        | ObserveError::NoCredential => now + reconcile.max(time::Duration::minutes(15)),
        _ => backoff(attempts, now),
    }
}

/// `now + min(60 s * 2^attempts, 30 min)`.
fn backoff(attempts: i64, now: OffsetDateTime) -> OffsetDateTime {
    let exp = attempts.clamp(0, 20) as u32;
    let secs = 60i64.saturating_mul(1i64 << exp).min(30 * 60);
    now + time::Duration::seconds(secs)
}

/// The work item's repo and PR (`None` for `REPO_WORK`); `None` when its forge word is
/// unknown.
pub fn work_target(work: &EngineWork) -> Option<(ForgeRepo, Option<i64>)> {
    let forge = ForgeKind::from_str(&work.key.forge).ok()?;
    let repo = ForgeRepo {
        forge,
        host: work.key.host.clone(),
        path: work.key.repo_path.clone(),
    };
    let pr = (work.key.number != REPO_WORK).then_some(work.key.number);
    Some((repo, pr))
}

/// The repos to read: projects with enabled stages, `github_enabled` and a repo that parses
/// (the old poller's filter), deduped. A project whose repository no GitHub App
/// installation can see any more (every link gone, `Project::no_longer_visible`) is skipped;
/// the projects are read only when some delivery qualifies. Also the repository of every
/// linked PR the engine follows (in flight, which holds a done task's late link until its
/// last stage, or settled within `SETTLED_FOLLOW` of `now`), so a PR linked from another
/// project's repository is read even when that project has no stages of its own.
pub async fn qualifying_repos(
    store: &dyn Store,
    host: &str,
    now: OffsetDateTime,
) -> StoreResult<Vec<ForgeRepo>> {
    let mut candidates = Vec::new();
    for d in store.list_project_delivery().await? {
        if d.stages.is_empty() || !d.github_enabled {
            continue;
        }
        if let Some(repo) = d.repo.as_deref().and_then(RepoRef::parse) {
            candidates.push((d.project_id, repo.to_string()));
        }
    }
    let mut paths = BTreeSet::new();
    let mut linked = Vec::new();
    if !candidates.is_empty() {
        // Every (project, repo) pair is kept: the visibility filter below runs per project,
        // and `paths` dedupes what is left.
        for (project, path) in store.followed_pr_repos(now - SETTLED_FOLLOW).await? {
            if let Some(repo) = RepoRef::parse(&path) {
                let pair = (project, repo.to_string());
                if !linked.contains(&pair) {
                    linked.push(pair);
                }
            }
        }
    }
    candidates.extend(linked);
    if !candidates.is_empty() {
        let gone: HashSet<ProjectId> = store
            .list_projects()
            .await?
            .into_iter()
            .filter(|p| p.no_longer_visible())
            .map(|p| p.id)
            .collect();
        paths.extend(
            candidates
                .into_iter()
                .filter(|(project, _)| !gone.contains(project))
                .map(|(_, path)| path),
        );
    }
    Ok(paths
        .into_iter()
        .map(|path| ForgeRepo {
            forge: ForgeKind::Github,
            host: host.to_string(),
            path,
        })
        .collect())
}

/// Whether `repo` is one `qualifying_repos(store, &repo.host, now)` would list, read
/// cheaply for a webhook: a project with stages configured for the repository answers it
/// without `followed_pr_repos` (the in-flight query); only a repository no visible project
/// has configured falls back to the followed PRs. Like `qualifying_repos`, which stamps the
/// engine's one host on every path it lists, it compares paths only: a stored repo has no host.
pub async fn repo_tracked(
    store: &dyn Store,
    repo: &ForgeRepo,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    if repo.forge != ForgeKind::Github {
        return Ok(false);
    }
    let mut any = false;
    let mut configured = Vec::new();
    for d in store.list_project_delivery().await? {
        if d.stages.is_empty() || !d.github_enabled {
            continue;
        }
        if let Some(r) = d.repo.as_deref().and_then(RepoRef::parse) {
            any = true;
            if r.to_string().eq_ignore_ascii_case(&repo.path) {
                configured.push(d.project_id);
            }
        }
    }
    // `qualifying_repos` follows no linked PR when no project qualifies.
    if !any {
        return Ok(false);
    }
    let gone: HashSet<ProjectId> = store
        .list_projects()
        .await?
        .into_iter()
        .filter(|p| p.no_longer_visible())
        .map(|p| p.id)
        .collect();
    if configured.iter().any(|p| !gone.contains(p)) {
        return Ok(true);
    }
    Ok(store
        .followed_pr_repos(now - SETTLED_FOLLOW)
        .await?
        .into_iter()
        .any(|(project, path)| {
            !gone.contains(&project)
                && RepoRef::parse(&path)
                    .is_some_and(|r| r.to_string().eq_ignore_ascii_case(&repo.path))
        }))
}

/// One `Reconcile` repo item per qualifying repo, `not_before = now`. How many.
pub async fn enqueue_reconcile(
    store: &dyn Store,
    host: &str,
    now: OffsetDateTime,
) -> StoreResult<usize> {
    let repos = qualifying_repos(store, host, now).await?;
    for repo in &repos {
        let key: PrKey = repo.key(REPO_WORK);
        store
            .enqueue_engine_work(&NewEngineWork {
                key: &key,
                reason: WorkReason::Reconcile,
                origin: WorkOrigin::Reconcile,
                origin_detail: None,
                not_before: now,
                now,
            })
            .await?;
    }
    Ok(repos.len())
}

/// A PR read a rule's needs asked for (a field it needs is stale). Queued as `Reconcile`,
/// which never pulls a later `not_before` forward: a PR backing off, or waiting for the
/// budget, is not read again on every rule pass.
pub async fn enqueue_read(
    store: &dyn Store,
    key: &PrKey,
    now: OffsetDateTime,
) -> StoreResult<EngineWork> {
    store
        .enqueue_engine_work(&NewEngineWork {
            key,
            reason: WorkReason::Reconcile,
            origin: WorkOrigin::Reconcile,
            origin_detail: None,
            not_before: now,
            now,
        })
        .await
}

/// One `Nudge` repo item from `origin`, `not_before = now`.
pub async fn enqueue_nudge(
    store: &dyn Store,
    repo: &ForgeRepo,
    origin: WorkOrigin,
    now: OffsetDateTime,
) -> StoreResult<EngineWork> {
    let key = repo.key(REPO_WORK);
    store
        .enqueue_engine_work(&NewEngineWork {
            key: &key,
            reason: WorkReason::Nudge,
            origin,
            origin_detail: None,
            not_before: now,
            now,
        })
        .await
}

#[cfg(test)]
mod tests {
    use time::Duration;
    use time::macros::datetime;

    use super::*;

    #[test]
    fn retry_at_by_class() {
        let now = datetime!(2026-12-09 12:00 UTC);
        let until = datetime!(2026-12-09 12:42 UTC);
        let rec = Duration::minutes(10);
        let sec = ObserveError::SecondaryLimit { until };
        assert_eq!(retry_at(&sec, 3, now, rec), until);
        let perm = ObserveError::MissingPermission {
            credential: String::new(),
            permission: None,
        };
        assert_eq!(retry_at(&perm, 0, now, rec), now + Duration::minutes(15));
        assert_eq!(
            retry_at(&perm, 0, now, Duration::minutes(20)),
            now + Duration::minutes(20)
        );
        let t = ObserveError::Transient("x".into());
        assert_eq!(retry_at(&t, 0, now, rec), now + Duration::seconds(60));
        assert_eq!(retry_at(&t, 10, now, rec), now + Duration::minutes(30));
    }

    #[test]
    fn retry_at_credential_classes() {
        let now = datetime!(2026-12-09 12:00 UTC);
        let rec = Duration::minutes(10);
        let mismatch = ObserveError::Credential {
            class: "key_mismatch",
            message: "x".into(),
        };
        assert_eq!(
            retry_at(&mismatch, 0, now, rec),
            now + Duration::minutes(15)
        );
        let mint = ObserveError::Credential {
            class: "token_mint_failed",
            message: "HTTP 502".into(),
        };
        assert_eq!(retry_at(&mint, 0, now, rec), now + Duration::seconds(60));
        let rejected = ObserveError::InvalidCredential {
            credential: "App".into(),
        };
        assert_eq!(
            retry_at(&rejected, 0, now, rec),
            now + Duration::minutes(15)
        );
    }
}
