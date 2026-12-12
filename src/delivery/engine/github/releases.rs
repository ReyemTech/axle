//! The GitHub adapter's release side: releases or tags, deployments with their latest
//! status, and the compare API for containment. All REST, through the transport's lanes
//! and budget like every other read.

use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::GithubForge;
use crate::delivery::engine::forge::{MERGED_FROM, MERGED_FROM_PAGES, ObserveError, ReleaseList};
use crate::delivery::engine::model::{
    DeployState, DeploymentSeen, ForgeRepo, LandedVia, ReleaseSeen,
};

/// Releases read (GitHub lists newest first).
pub const RELEASES_PATH: &str = "releases?per_page=20";
/// Tags read.
pub const TAGS_PATH: &str = "tags?per_page=50";
/// Deployments read.
pub const DEPLOYMENTS_PATH: &str = "deployments?per_page=30";
/// Deployments whose latest status is read per read, newest first after the cursor
/// (`GithubForge::deploy_cursors`); settled statuses are remembered and not read again.
pub const MAX_DEPLOYMENT_STATUSES: usize = 5;

#[derive(Deserialize)]
struct Release {
    id: i64,
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    published_at: Option<String>,
}

#[derive(Deserialize)]
struct Tag {
    name: String,
}

#[derive(Deserialize)]
struct Deployment {
    id: i64,
    sha: String,
    #[serde(default)]
    environment: String,
    created_at: String,
}

#[derive(Deserialize)]
struct Status {
    state: String,
    environment_url: Option<String>,
    target_url: Option<String>,
}

#[derive(Deserialize)]
struct Pull {
    number: i64,
    merged_at: Option<String>,
    merge_commit_sha: Option<String>,
}

#[derive(Deserialize)]
struct Compare {
    status: String,
}

fn parse(t: Option<&str>) -> Option<OffsetDateTime> {
    t.and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
}

/// `success` counts; `failure`, `error` and `inactive` never do; anything else is pending.
pub fn deploy_state(word: &str) -> DeployState {
    match word {
        "success" => DeployState::Success,
        "failure" | "error" | "inactive" => DeployState::Failed,
        _ => DeployState::Pending,
    }
}

/// Whether a compare's status says its head contains its base.
pub fn compare_contains(status: &str) -> bool {
    matches!(status, "ahead" | "identical")
}

/// A ref is safe in a path: no empty, `.` or `..` segment.
fn plain_ref(name: &str) -> bool {
    !name.is_empty()
        && name
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

impl GithubForge {
    pub(super) async fn read_releases(
        &self,
        repo: &ForgeRepo,
        list: ReleaseList,
    ) -> Result<Option<Vec<ReleaseSeen>>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let base = format!("/repos/{}/{}/", r.owner, r.name);
        let mut out: Vec<ReleaseSeen> = match list {
            ReleaseList::Releases => {
                let (rows, _): (Vec<Release>, _) = self
                    .transport
                    .rest_get(&r, &format!("{base}{RELEASES_PATH}"))
                    .await?;
                rows.into_iter()
                    .map(|x| ReleaseSeen {
                        id: format!("release:{}", x.id),
                        tag: x.tag_name,
                        draft: x.draft,
                        prerelease: x.prerelease,
                        published_at: parse(x.published_at.as_deref()),
                        contains: None,
                    })
                    .collect()
            }
            ReleaseList::Tags => {
                let (rows, _): (Vec<Tag>, _) = self
                    .transport
                    .rest_get(&r, &format!("{base}{TAGS_PATH}"))
                    .await?;
                rows.into_iter()
                    .map(|t| ReleaseSeen {
                        id: format!("tag:{}", t.name),
                        tag: t.name,
                        draft: false,
                        prerelease: false,
                        published_at: None,
                        contains: None,
                    })
                    .collect()
            }
        };
        // GitHub lists newest first; the engine keeps oldest first.
        out.reverse();
        Ok(Some(out))
    }

    pub(super) async fn read_deployments(
        &self,
        repo: &ForgeRepo,
        environment: Option<&str>,
    ) -> Result<Option<Vec<DeploymentSeen>>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let base = format!("/repos/{}/{}/", r.owner, r.name);
        let (rows, _): (Vec<Deployment>, _) = self
            .transport
            .rest_get(&r, &format!("{base}{DEPLOYMENTS_PATH}"))
            .await?;
        let repo_key = repo.path.to_ascii_lowercase();
        // The rotation runs over the environment-filtered list, so its cursor is kept per
        // environment: one shared by environments would never be found in the other's list.
        let cursor_key = (
            repo_key.clone(),
            environment.unwrap_or_default().to_ascii_lowercase(),
        );
        // Newest first, as GitHub lists them.
        let rows: Vec<Deployment> = rows
            .into_iter()
            .filter(|d| environment.is_none_or(|e| d.environment.eq_ignore_ascii_case(e)))
            .collect();
        let settled = |id: i64| {
            self.deploy_states
                .lock()
                .map(|m| m.get(&(repo_key.clone(), id)).cloned())
                .unwrap_or_default()
        };
        // The deployments whose status is read now: at most `MAX_DEPLOYMENT_STATUSES` not
        // yet settled, starting after the one read last, so a run of pending or failing
        // newer deployments does not hide an older success for good.
        let mut unsettled: Vec<i64> = rows
            .iter()
            .map(|d| d.id)
            .filter(|id| settled(*id).is_none())
            .collect();
        let cursor = self
            .deploy_cursors
            .lock()
            .ok()
            .and_then(|m| m.get(&cursor_key).copied());
        if let Some(i) = cursor.and_then(|c| unsettled.iter().position(|id| *id == c)) {
            unsettled.rotate_left(i + 1);
        }
        unsettled.truncate(MAX_DEPLOYMENT_STATUSES);
        let mut out = Vec::new();
        for d in rows {
            let Some(created_at) = parse(Some(&d.created_at)) else {
                continue;
            };
            let (state, url) = match settled(d.id) {
                Some(known) => known,
                None if unsettled.contains(&d.id) => {
                    let (statuses, _): (Vec<Status>, _) = self
                        .transport
                        .rest_get(
                            &r,
                            &format!("{base}deployments/{}/statuses?per_page=1", d.id),
                        )
                        .await?;
                    if let Ok(mut m) = self.deploy_cursors.lock() {
                        m.insert(cursor_key.clone(), d.id);
                    }
                    let latest = statuses.into_iter().next();
                    let state = latest
                        .as_ref()
                        .map_or(DeployState::Pending, |s| deploy_state(&s.state));
                    let url = latest.and_then(|s| s.environment_url.or(s.target_url));
                    if state != DeployState::Pending
                        && let Ok(mut m) = self.deploy_states.lock()
                    {
                        m.insert((repo_key.clone(), d.id), (state, url.clone()));
                    }
                    (state, url)
                }
                // Not read on this pass: a later pass reaches it.
                None => (DeployState::Pending, None),
            };
            out.push(DeploymentSeen {
                id: format!("deployment:{}", d.id),
                environment: d.environment,
                sha: d.sha,
                created_at,
                state,
                url,
                contains: None,
            });
        }
        out.reverse();
        Ok(Some(out))
    }

    pub(super) async fn read_contains(
        &self,
        repo: &ForgeRepo,
        commit: &str,
        target: &str,
    ) -> Result<Option<bool>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        if !plain_ref(commit) || !plain_ref(target) {
            return Ok(None);
        }
        let path = format!(
            "/repos/{}/{}/compare/{commit}...{target}?per_page=1",
            r.owner, r.name
        );
        match self.transport.rest_get::<Compare>(&r, &path).await {
            Ok((c, _)) => Ok(Some(compare_contains(&c.status))),
            // GitHub knows no such commit or ref: it cannot contain the merge.
            Err(ObserveError::NotFound) => Ok(Some(false)),
            Err(e) => Err(e),
        }
    }

    /// `GET /pulls?state=closed&head={owner}:{branch}&base={base}`, every page up to
    /// `MERGED_FROM_PAGES`: the merged ones (a closed PR without `merged_at` never merged).
    /// A list longer than that is an error, never a partial answer: the PR that carried the
    /// work could be on a page not read.
    pub(super) async fn read_merged_from(
        &self,
        repo: &ForgeRepo,
        branch: &str,
        base: &str,
    ) -> Result<Option<Vec<LandedVia>>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        if !plain_ref(branch) || !plain_ref(base) {
            return Ok(Some(Vec::new()));
        }
        let mut out = Vec::new();
        let mut page = 1u32;
        loop {
            let query: String = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("state", "closed")
                .append_pair("head", &format!("{}:{branch}", r.owner))
                .append_pair("base", base)
                .append_pair("per_page", &MERGED_FROM.to_string())
                .append_pair("page", &page.to_string())
                .finish();
            let path = format!("/repos/{}/{}/pulls?{query}", r.owner, r.name);
            let (rows, next): (Vec<Pull>, _) = self.transport.rest_get(&r, &path).await?;
            out.extend(
                rows.into_iter()
                    .filter(|p| p.merged_at.is_some())
                    .map(|p| LandedVia {
                        number: p.number,
                        merge_commit_sha: p.merge_commit_sha,
                        merged_at: parse(p.merged_at.as_deref()),
                    }),
            );
            match next {
                None => return Ok(Some(out)),
                Some(_) if page >= MERGED_FROM_PAGES => {
                    return Err(ObserveError::Query {
                        messages: vec![format!(
                            "more than {} closed PRs from one branch",
                            MERGED_FROM * MERGED_FROM_PAGES as usize
                        )],
                    });
                }
                Some(n) => page = n.max(page + 1),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        assert_eq!(deploy_state("success"), DeployState::Success);
        assert_eq!(deploy_state("inactive"), DeployState::Failed);
        assert_eq!(deploy_state("in_progress"), DeployState::Pending);
        assert!(compare_contains("identical") && compare_contains("ahead"));
        assert!(!compare_contains("behind") && !compare_contains("diverged"));
        assert!(!plain_ref("a/../b") && plain_ref("v1.2.0") && plain_ref("release/v1"));
    }
}
