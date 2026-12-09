//! The `Forge` trait: what the engine needs from a forge to observe change requests.

use std::collections::HashMap;

use async_trait::async_trait;
use time::OffsetDateTime;

use super::model::{ForgeKind, ForgeRepo, PrSnapshot};

/// What the engine already holds for a change request, so the adapter can skip the patch
/// fetch when neither the head nor the target branch has changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHead {
    pub head_sha: String,
    /// The target (base) branch the patch was read against; `None` when not recorded. A
    /// retarget changes the patch without a push.
    pub target_branch: Option<String>,
    pub patch_hash: Option<String>,
}

/// Known heads by change request number.
pub type KnownHeads = HashMap<i64, KnownHead>;

/// The open change requests of one repository.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoObservation {
    pub snapshots: Vec<PrSnapshot>,
    /// The forge had more than the adapter read.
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

/// Why an observation failed. Never carries a credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ObserveError {
    #[error("no credential for this repository")]
    NoCredential,
    #[error("the credential was rejected")]
    InvalidCredential,
    #[error("the credential lacks a permission{}", .permission.as_ref().map(|p| format!(": {p}")).unwrap_or_default())]
    MissingPermission { permission: Option<String> },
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
}

impl ObserveError {
    /// The stable word stored in `engine_work.last_error_class`.
    pub fn class(&self) -> &'static str {
        match self {
            Self::NoCredential => "no_credential",
            Self::InvalidCredential => "invalid_credential",
            Self::MissingPermission { .. } => "missing_permission",
            Self::NotFound => "not_found",
            Self::RateLimited { .. } => "rate_limited",
            Self::SecondaryLimit { .. } => "secondary_limit",
            Self::BudgetCapped { .. } => "budget_capped",
            Self::Query { .. } => "query",
            Self::Transient(_) => "transient",
            Self::Decode => "decode",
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
}

/// A forge adapter. This step declares only observation; `perform` and `contains` are
/// declared in DE 3/8, `releases` and `deployments` in DE 4/8, `parse_webhook` in DE 5/8.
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

    /// One change request in any state; `None` when the forge shows none.
    async fn observe_one(
        &self,
        repo: &ForgeRepo,
        number: i64,
        known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError>;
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
            (ObserveError::InvalidCredential, "invalid_credential", false),
            (
                ObserveError::MissingPermission { permission: None },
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
        ];
        for (err, class, limited) in cases {
            assert_eq!(err.class(), class);
            assert_eq!(err.until(), limited.then_some(t), "{class}");
        }
    }

    #[test]
    fn missing_permission_names_the_permission() {
        let e = ObserveError::MissingPermission {
            permission: Some("pull_requests=read".into()),
        };
        assert!(e.to_string().contains("pull_requests=read"));
        assert!(
            !ObserveError::MissingPermission { permission: None }
                .to_string()
                .contains(':')
        );
    }
}
