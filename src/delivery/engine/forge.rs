//! The `Forge` trait: what the engine needs from a forge to observe change requests.

use std::collections::HashMap;

use async_trait::async_trait;
use time::OffsetDateTime;

use super::model::{
    ChangedFile, DeploymentSeen, ForgeKind, ForgeRepo, LandedVia, PrSnapshot, ReleaseSeen,
};

/// What the engine already holds for a change request, so the adapter can skip the patch
/// fetch when neither the head nor the target branch has changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHead {
    pub head_sha: String,
    /// The target (base) branch the patch was read against; `None` when not recorded. A
    /// retarget changes the patch without a push.
    pub target_branch: Option<String>,
    pub patch_hash: Option<String>,
    /// When the patch read for this head last failed; `None` when the hash was read, or is
    /// unknown by nature. A failed hash is carried only until it is `PATCH_RETRY_AFTER`
    /// old, then the files are read again.
    pub patch_failed_at: Option<OffsetDateTime>,
    /// The forge's file list read for this head and target (`ChangeRequest::files_listed`);
    /// `None` when the stored snapshot holds none. An open change request without one reads
    /// its files again.
    pub files: Option<ListedFiles>,
}

/// A change request's files as the forge listed them for one head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFiles {
    pub files: Vec<ChangedFile>,
    /// The list holds every file; `false` when it was cut at `MAX_PR_FILES`.
    pub complete: bool,
    /// The changed hunks read with the list (`ChangeRequest::hunks`); `None` from a stored
    /// snapshot written before they were read.
    pub hunks: Option<crate::delivery::hunks::HunkSet>,
}

/// Known heads by change request number.
pub type KnownHeads = HashMap<i64, KnownHead>;

/// The open change requests of one repository.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoObservation {
    pub snapshots: Vec<PrSnapshot>,
    /// The forge had more than the adapter read: the pass stopped at its page cap, or went
    /// on from where an earlier pass stopped instead of starting at the top.
    pub truncated: bool,
    /// The pass stopped part-way on this error; `snapshots` are the change requests it
    /// finished before it. The engine stores them, then retries the item.
    pub stopped: Option<ObserveError>,
}

/// What an adapter can do; the engine plans around the gaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub batch_observe: bool,
    pub required_checks: bool,
    pub review_threads: bool,
    pub exact_merge_method: bool,
}

/// Why an observation failed. Names the credential (`App`, `AXL_GITHUB_TOKEN`, …) where one
/// was refused, never its text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ObserveError {
    #[error("no credential for this repository")]
    NoCredential,
    #[error("{}", rejected_text(.credential))]
    InvalidCredential { credential: String },
    #[error("{}", missing_text(.credential, .permission.as_deref()))]
    MissingPermission {
        credential: String,
        permission: Option<String>,
    },
    #[error("the forge shows no such repository or change request")]
    NotFound,
    #[error("rate limited until {until}")]
    RateLimited { until: OffsetDateTime },
    #[error("secondary rate limit until {until}")]
    SecondaryLimit { until: OffsetDateTime },
    #[error("request budget capped until {until}")]
    BudgetCapped { until: OffsetDateTime },
    #[error("query rejected: {}", .messages.join("; "))]
    Query { messages: Vec<String> },
    #[error("transient failure: {0}")]
    Transient(String),
    #[error("the forge's answer could not be decoded")]
    Decode,
    #[error("the forge path is not a directory")]
    NotDirectory,
    /// The chosen credential could not be used (see `CredentialError::class`).
    #[error("{message}")]
    Credential {
        class: &'static str,
        message: String,
    },
}

fn rejected_text(credential: &str) -> String {
    if credential.is_empty() {
        "the credential was rejected".to_string()
    } else {
        format!("GitHub rejected {credential}")
    }
}

/// "App missing Pull requests: read"; unnamed: "the credential lacks a permission: …".
fn missing_text(credential: &str, permission: Option<&str>) -> String {
    let named = permission
        .map(crate::delivery::github::permissions::describe)
        .filter(|p| !p.is_empty());
    match (credential.is_empty(), named) {
        (true, Some(p)) => format!("the credential lacks a permission: {p}"),
        (true, None) => "the credential lacks a permission".to_string(),
        (false, Some(p)) => format!("{credential} missing {p}"),
        (false, None) => format!("{credential} lacks a permission"),
    }
}

impl ObserveError {
    /// The stable word stored in `engine_work.last_error_class`.
    pub fn class(&self) -> &'static str {
        match self {
            Self::NoCredential => "no_credential",
            Self::InvalidCredential { .. } => "invalid_credential",
            Self::MissingPermission { .. } => "missing_permission",
            Self::NotFound => "not_found",
            Self::RateLimited { .. } => "rate_limited",
            Self::SecondaryLimit { .. } => "secondary_limit",
            Self::BudgetCapped { .. } => "budget_capped",
            Self::Query { .. } => "query",
            Self::Transient(_) => "transient",
            Self::Decode => "decode",
            Self::NotDirectory => "not_directory",
            Self::Credential { class, .. } => class,
        }
    }

    /// The forge-given time to try again, for the three limit classes.
    pub fn until(&self) -> Option<OffsetDateTime> {
        match self {
            Self::RateLimited { until }
            | Self::SecondaryLimit { until }
            | Self::BudgetCapped { until } => Some(*until),
            _ => None,
        }
    }

    /// Names the credential on an error that concerns it (a 401 or a missing permission).
    pub fn with_credential(self, name: &str) -> Self {
        match self {
            Self::InvalidCredential { .. } => Self::InvalidCredential {
                credential: name.to_string(),
            },
            Self::MissingPermission { permission, .. } => Self::MissingPermission {
                credential: name.to_string(),
                permission,
            },
            other => other,
        }
    }
}

/// A forge adapter: observation, and (DE 4/8) the release, deployment and containment
/// reads the release rules need. `perform` comes with the cutover.
#[async_trait]
pub trait Forge: Send + Sync {
    fn kind(&self) -> ForgeKind;

    /// The host this adapter's `ForgeRepo`s carry (`github.com`, a self-hosted host).
    fn host(&self) -> &str;

    fn capabilities(&self) -> Capabilities;

    /// Open change requests of `repo`, batched and paged. `known` lets the adapter skip the
    /// patch fetch for an unchanged head.
    async fn observe_repo(
        &self,
        repo: &ForgeRepo,
        known: &KnownHeads,
    ) -> Result<RepoObservation, ObserveError>;

    /// Puts back where the next `observe_repo` of `repo` starts, as it was before the last
    /// one: the engine could not store what that pass read, so its pages are read again
    /// instead of skipped until the rotation comes round. Adapters that keep no cursor do
    /// nothing.
    fn rewind(&self, _repo: &ForgeRepo) {}

    /// One change request in any state; `None` when the forge shows none.
    async fn observe_one(
        &self,
        repo: &ForgeRepo,
        number: i64,
        known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError>;

    /// The repository's recent releases (`ReleaseList::Releases`) or tags, oldest first,
    /// with `contains` unset. `Ok(None)`: this forge cannot list them.
    async fn releases(
        &self,
        _repo: &ForgeRepo,
        _list: ReleaseList,
    ) -> Result<Option<Vec<ReleaseSeen>>, ObserveError> {
        Ok(None)
    }

    /// The repository's recent deployments to `environment` (any when `None`), oldest
    /// first, each with its latest status and `contains` unset. `Ok(None)`: not supported.
    async fn deployments(
        &self,
        _repo: &ForgeRepo,
        _environment: Option<&str>,
    ) -> Result<Option<Vec<DeploymentSeen>>, ObserveError> {
        Ok(None)
    }

    /// The repository's `RECENT_CHANGES` most recently updated change requests, open,
    /// merged or closed, newest first. `Ok(None)`: not supported.
    async fn recent_changes(
        &self,
        _repo: &ForgeRepo,
    ) -> Result<Option<Vec<RecentChange>>, ObserveError> {
        Ok(None)
    }

    /// Whether `target` (a commit or ref) contains `commit`. `Ok(None)`: not supported.
    async fn contains(
        &self,
        _repo: &ForgeRepo,
        _commit: &str,
        _target: &str,
    ) -> Result<Option<bool>, ObserveError> {
        Ok(None)
    }

    /// Every change request from `branch` (in `repo` itself) merged into `base`, in any
    /// order; an error rather than a partial list when there are more than the adapter
    /// reads (`MERGED_FROM` per page, `MERGED_FROM_PAGES` pages). `Ok(None)`: not supported.
    async fn merged_from(
        &self,
        _repo: &ForgeRepo,
        _branch: &str,
        _base: &str,
    ) -> Result<Option<Vec<LandedVia>>, ObserveError> {
        Ok(None)
    }

    /// The repository's registered stacks, open or not, newest first, at most the adapter's
    /// page cap (`StackList::complete`). `Ok(None)`: this forge has no stacks, or the
    /// repository has them turned off.
    async fn stacks(&self, _repo: &ForgeRepo) -> Result<Option<StackList>, ObserveError> {
        Ok(None)
    }
}

/// The forge's registered stacks of one repository (`Forge::stacks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackList {
    pub stacks: Vec<ForgeStack>,
    /// Every stack was read; `false` when the list was cut at the adapter's page cap, so a
    /// change request in none of `stacks` may still be in one.
    pub complete: bool,
}

/// One registered stack: its number, whether it is open, and its members bottom to top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeStack {
    pub number: i64,
    pub open: bool,
    pub members: Vec<i64>,
}

/// Change requests `Forge::merged_from` reads per page.
pub const MERGED_FROM: usize = 100;
/// Pages `Forge::merged_from` reads before it gives up.
pub const MERGED_FROM_PAGES: u32 = 3;

/// A recently updated change request in any state, for the fallback match by short id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentChange {
    pub number: i64,
    pub title: String,
    pub source_branch: String,
    pub open: bool,
    pub draft: bool,
    /// The author is a bot account (GitHub's user `type` is `Bot`).
    pub author_bot: bool,
}

/// How many recently updated change requests `Forge::recent_changes` reads.
pub const RECENT_CHANGES: usize = 50;

/// Which release list `Forge::releases` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseList {
    Releases,
    Tags,
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    #[test]
    fn observe_error_classes() {
        let t = datetime!(2026-12-09 12:00 UTC);
        let cases: Vec<(ObserveError, &str, bool)> = vec![
            (ObserveError::NoCredential, "no_credential", false),
            (
                ObserveError::InvalidCredential {
                    credential: String::new(),
                },
                "invalid_credential",
                false,
            ),
            (
                ObserveError::MissingPermission {
                    credential: String::new(),
                    permission: None,
                },
                "missing_permission",
                false,
            ),
            (ObserveError::NotFound, "not_found", false),
            (ObserveError::RateLimited { until: t }, "rate_limited", true),
            (
                ObserveError::SecondaryLimit { until: t },
                "secondary_limit",
                true,
            ),
            (
                ObserveError::BudgetCapped { until: t },
                "budget_capped",
                true,
            ),
            (
                ObserveError::Query {
                    messages: vec!["bad".into()],
                },
                "query",
                false,
            ),
            (ObserveError::Transient("reset".into()), "transient", false),
            (ObserveError::Decode, "decode", false),
            (ObserveError::NotDirectory, "not_directory", false),
            (
                ObserveError::Credential {
                    class: "key_mismatch",
                    message: "x".into(),
                },
                "key_mismatch",
                false,
            ),
        ];
        for (err, class, limited) in cases {
            assert_eq!(err.class(), class);
            assert_eq!(err.until(), limited.then_some(t), "{class}");
        }
    }

    #[test]
    fn missing_permission_names_the_permission() {
        let e = ObserveError::MissingPermission {
            credential: String::new(),
            permission: Some("pull_requests=read".into()),
        };
        assert!(e.to_string().contains("Pull requests: read"), "{e}");
        assert!(
            !ObserveError::MissingPermission {
                credential: String::new(),
                permission: None
            }
            .to_string()
            .contains(':')
        );
    }

    #[test]
    fn missing_permission_names_credential() {
        let e = ObserveError::MissingPermission {
            credential: String::new(),
            permission: Some("pull_requests=read".into()),
        }
        .with_credential("App");
        assert_eq!(e.to_string(), "App missing Pull requests: read");
        assert_eq!(e.class(), "missing_permission");
        let r = ObserveError::InvalidCredential {
            credential: String::new(),
        }
        .with_credential("AXL_GITHUB_TOKEN");
        assert_eq!(r.to_string(), "GitHub rejected AXL_GITHUB_TOKEN");
        assert_eq!(
            ObserveError::NotFound.with_credential("App"),
            ObserveError::NotFound
        );
    }
}
