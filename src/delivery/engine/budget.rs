//! `delivery.github_budget_percent` per GitHub credential: the share of a credential's rate
//! budget the engine may spend per window.
//!
//! The setting is per project, but a budget belongs to a credential, and one credential (an
//! App installation, a token) serves the repositories of several projects. A credential's
//! percent is the **lowest** among the projects whose repositories it served last; a
//! repository no project reads counts with the workspace value (the owner's defaults, else
//! the built-in 60), and so does a credential that has served nothing yet. A project no App
//! installation sees any more (`Project::no_longer_visible`) does not count. The lowest wins
//! so that a project which asks the engine to leave more of a shared budget to other tools
//! gets that, whatever its neighbours set.
//!
//! The runner resolves a [`BudgetPercents`] from the settings and the projects' delivery each
//! tick and hands it to the transport, which looks a credential's percent up on each reserve:
//! a change applies from the next request, without a restart.

use std::collections::HashMap;

use crate::domain::{ProjectDelivery, ProjectId};
use crate::service::settings::AllEffective;
use crate::settings::{DEFAULT_GITHUB_BUDGET_PERCENT, Effective, Source};
use crate::store::{Store, StoreResult};

/// The setting's key.
pub const KEY: &str = "delivery.github_budget_percent";

/// Where a credential's percent comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PercentSource {
    /// Nothing sets it: the built-in default.
    Default,
    /// The owner's defaults (every project that sets nothing of its own).
    Workspace,
    /// One project's override; `repo` is the repository it reads (`owner/name`).
    Project { id: ProjectId, repo: String },
}

/// A credential's percent and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectivePercent {
    pub percent: u8,
    pub source: PercentSource,
}

impl EffectivePercent {
    /// `percent` from the built-in default.
    pub fn default_of(percent: u8) -> Self {
        Self {
            percent: percent.clamp(1, 100),
            source: PercentSource::Default,
        }
    }

    /// `e`'s value; a project's own override names `project`.
    fn of(e: &Effective, project: Option<(ProjectId, &str)>) -> Self {
        let source = match (e.get(KEY).map(|s| s.source), project) {
            (Some(Source::Project), Some((id, repo))) => PercentSource::Project {
                id,
                repo: repo.to_string(),
            },
            (Some(Source::Project | Source::User), _) => PercentSource::Workspace,
            _ => PercentSource::Default,
        };
        Self {
            percent: e.github_budget_percent(),
            source,
        }
    }

    /// The lower of two; on a tie the one already held.
    fn lower(self, other: Self) -> Self {
        if other.percent < self.percent {
            other
        } else {
            self
        }
    }
}

/// Every repository's percent, and the workspace value for the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetPercents {
    workspace: EffectivePercent,
    /// Keyed by the lowercased `owner/name`.
    repos: HashMap<String, EffectivePercent>,
    /// Repositories only projects no installation sees any more read: skipped, not counted
    /// at the workspace value.
    gone: std::collections::HashSet<String>,
}

impl BudgetPercents {
    /// `percent` for every credential (before the first resolve).
    pub fn uniform(percent: u8) -> Self {
        Self {
            workspace: EffectivePercent::default_of(percent),
            repos: HashMap::new(),
            gone: Default::default(),
        }
    }

    /// Each repository the engine reads for a project (its own with delivery stages and
    /// GitHub on, and those of the PRs it `followed`, as `queue::qualifying_repos` reads
    /// them), at the lowest percent among the projects that read it; the owner's value for
    /// the rest.
    pub fn resolve(
        all: &AllEffective,
        deliveries: &[ProjectDelivery],
        followed: &[(ProjectId, String)],
    ) -> Self {
        let own = deliveries
            .iter()
            .filter(|d| !d.stages.is_empty() && d.github_enabled)
            .filter_map(|d| Some((d.project_id, d.repo.as_deref()?)));
        let followed = followed.iter().map(|(p, r)| (*p, r.as_str()));
        let mut repos: HashMap<String, EffectivePercent> = HashMap::new();
        for (project, repo) in own.chain(followed) {
            let Some(repo) = crate::delivery::links::RepoRef::parse(repo) else {
                continue;
            };
            let path = repo.to_string();
            let p = EffectivePercent::of(all.get(Some(project)), Some((project, &path)));
            let held = repos.remove(&path);
            repos.insert(path, held.map_or(p.clone(), |h| h.lower(p)));
        }
        Self {
            workspace: EffectivePercent::of(all.get(None), None),
            repos,
            gone: Default::default(),
        }
    }

    /// Reads the settings, the projects' delivery and the PRs followed at `now`, and resolves
    /// them.
    pub async fn load(store: &dyn Store, now: time::OffsetDateTime) -> StoreResult<Self> {
        let all = crate::service::settings::all_effective(store).await?;
        let deliveries = store.list_project_delivery().await?;
        let followed = store
            .followed_pr_repos(now - super::compare::SETTLED_FOLLOW)
            .await?;
        // Like `queue::qualifying_repos`: a project no installation sees any more is not read.
        let gone: std::collections::HashSet<ProjectId> = store
            .list_projects()
            .await?
            .into_iter()
            .filter(|p| p.no_longer_visible())
            .map(|p| p.id)
            .collect();
        let (hidden, seen): (Vec<_>, Vec<_>) = deliveries
            .into_iter()
            .partition(|d| gone.contains(&d.project_id));
        let (hidden_followed, seen_followed): (Vec<_>, Vec<_>) =
            followed.into_iter().partition(|(p, _)| gone.contains(p));
        let mut out = Self::resolve(&all, &seen, &seen_followed);
        out.gone = Self::resolve(&all, &hidden, &hidden_followed)
            .repos
            .into_keys()
            .filter(|r| !out.repos.contains_key(r))
            .collect();
        Ok(out)
    }

    /// The percent of a credential that served `repos` (lowercased `owner/name`): the lowest
    /// among them, a repository no project reads counting with the workspace value and one
    /// only no-longer-visible projects read not counting; the workspace value when none is
    /// left.
    pub fn for_repos<'a>(&self, repos: impl IntoIterator<Item = &'a str>) -> EffectivePercent {
        let mut repos: Vec<&str> = repos
            .into_iter()
            .filter(|r| !self.gone.contains(*r))
            .collect();
        repos.sort_unstable();
        repos
            .into_iter()
            .map(|r| self.repos.get(r).unwrap_or(&self.workspace).clone())
            .reduce(EffectivePercent::lower)
            .unwrap_or_else(|| self.workspace.clone())
    }
}

impl Default for BudgetPercents {
    fn default() -> Self {
        Self::uniform(DEFAULT_GITHUB_BUDGET_PERCENT)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;
    use crate::domain::DeliveryStage;
    use crate::settings::StoredSetting;

    const NOW: time::OffsetDateTime = datetime!(2026-12-14 9:00 UTC);

    fn row(value: serde_json::Value) -> StoredSetting {
        StoredSetting {
            key: KEY.into(),
            value,
            updated_at: NOW,
            updated_by: "human".into(),
        }
    }

    fn delivery(id: ProjectId, repo: &str) -> ProjectDelivery {
        let p = crate::domain::Project {
            id,
            key: format!("github.com/{repo}"),
            display_name: repo.into(),
            created_at: NOW,
            local_host: None,
            adopt_key: None,
            source: crate::domain::ProjectSource::AgentCheckout,
            hidden_at: None,
            app_visible: None,
        };
        let mut d = ProjectDelivery::defaults(&p, NOW);
        d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
        d.github_enabled = true;
        d
    }

    /// The owner's rows and each project's.
    fn all(user: Option<u8>, projects: &[(ProjectId, u8)]) -> AllEffective {
        let user: Vec<_> = user.map(|v| row(json!(v))).into_iter().collect();
        AllEffective::from_rows(
            &user,
            projects
                .iter()
                .map(|(p, v)| (*p, vec![row(json!(v))]))
                .collect(),
        )
    }

    #[test]
    fn default_then_workspace_then_project() {
        let a = ProjectId::new();
        let d = [delivery(a, "acme/web")];
        let p = BudgetPercents::resolve(&all(None, &[]), &d, &[]);
        assert_eq!(p.for_repos(["acme/web"]), EffectivePercent::default_of(60));
        assert_eq!(p.for_repos([]), EffectivePercent::default_of(60));
        let p = BudgetPercents::resolve(&all(Some(80), &[]), &d, &[]);
        let workspace = EffectivePercent {
            percent: 80,
            source: PercentSource::Workspace,
        };
        assert_eq!(p.for_repos(["acme/web"]), workspace);
        assert_eq!(p.for_repos([]), workspace, "served nothing yet");
        let p = BudgetPercents::resolve(&all(Some(80), &[(a, 90)]), &d, &[]);
        assert_eq!(
            p.for_repos(["acme/web"]),
            EffectivePercent {
                percent: 90,
                source: PercentSource::Project {
                    id: a,
                    repo: "acme/web".into()
                }
            },
            "a project may set more than the workspace for its own credential"
        );
    }

    #[test]
    fn the_lowest_wins_across_projects_sharing_a_credential() {
        let (a, b, c) = (ProjectId::new(), ProjectId::new(), ProjectId::new());
        let d = [
            delivery(a, "acme/web"),
            delivery(b, "Acme/API"),
            delivery(c, "acme/infra"),
        ];
        let p = BudgetPercents::resolve(&all(Some(70), &[(a, 50), (b, 30)]), &d, &[]);
        // One App installation serves all three: b's 30 is the lowest.
        let shared = p.for_repos(["acme/web", "acme/api", "acme/infra"]);
        assert_eq!(shared.percent, 30);
        assert_eq!(
            shared.source,
            PercentSource::Project {
                id: b,
                repo: "acme/api".into()
            }
        );
        // A credential serving only c's repo has the workspace value.
        assert_eq!(p.for_repos(["acme/infra"]).percent, 70);
        // A repository no project reads counts with the workspace value.
        assert_eq!(p.for_repos(["acme/web", "other/repo"]).percent, 50);
        let p = BudgetPercents::resolve(&all(Some(20), &[(a, 50)]), &d, &[]);
        let low = p.for_repos(["acme/web", "acme/api"]);
        assert_eq!(
            (low.percent, low.source),
            (20, PercentSource::Workspace),
            "b inherits the workspace's 20, lower than a's own 50"
        );
    }

    #[test]
    fn two_projects_on_one_repo_take_the_lower() {
        let (a, b) = (ProjectId::new(), ProjectId::new());
        let d = [delivery(a, "acme/web"), delivery(b, "acme/web")];
        let p = BudgetPercents::resolve(&all(None, &[(a, 40), (b, 25)]), &d, &[]);
        assert_eq!(p.for_repos(["acme/web"]).percent, 25);
    }

    #[test]
    fn a_followed_pr_repo_counts_at_its_project_percent() {
        let a = ProjectId::new();
        let d = [delivery(a, "acme/web")];
        let p = BudgetPercents::resolve(
            &all(Some(70), &[(a, 25)]),
            &d,
            &[(a, "Acme/Lib".to_string())],
        );
        assert_eq!(
            p.for_repos(["acme/lib"]).percent,
            25,
            "not the workspace's 70"
        );
    }

    #[test]
    fn projects_the_engine_does_not_read_do_not_count() {
        let (a, b) = (ProjectId::new(), ProjectId::new());
        let mut off = delivery(b, "acme/api");
        off.stages.clear();
        let d = [delivery(a, "acme/web"), off];
        let p = BudgetPercents::resolve(&all(None, &[(b, 5)]), &d, &[]);
        assert_eq!(p.for_repos(["acme/web", "acme/api"]).percent, 60);
    }
}
