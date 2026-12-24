//! Shared advisory task-fit rules. These rules rank candidates only; callers must apply
//! existing eligibility and claim guards independently.

use std::collections::BTreeMap;

use time::{Duration, OffsetDateTime};

use crate::store::{CapabilityId, TaskRequirements};

pub const FIT_AGE_STEP: Duration = Duration::hours(24);
pub const FIT_MAX_AGE_BONUS: u8 = 4;

/// The declared state of one capability; the store owns it (profiles are persisted).
pub use crate::store::CapabilityState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementMatch {
    Satisfied,
    Unknown,
    Incapable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FitBucket {
    Unknown,
    Partial,
    Match,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fit {
    pub bucket: FitBucket,
    pub score: u8,
    pub match_state: RequirementMatch,
}

/// Incapable is a hard requirement failure; unknown stays eligible and receives no positive
/// credit. Empty requirements have a neutral match score.
pub fn capability_fit(
    requirements: &TaskRequirements,
    profile: &BTreeMap<CapabilityId, CapabilityState>,
) -> Fit {
    if requirements.is_empty() {
        return Fit {
            bucket: FitBucket::Match,
            score: 50,
            match_state: RequirementMatch::Satisfied,
        };
    }
    let mut capable = 0usize;
    let mut unknown = 0usize;
    for id in requirements.as_slice() {
        match profile.get(id).copied().unwrap_or(CapabilityState::Unknown) {
            CapabilityState::Incapable => {
                return Fit {
                    bucket: FitBucket::Unknown,
                    score: 0,
                    match_state: RequirementMatch::Incapable,
                };
            }
            CapabilityState::Capable => capable += 1,
            CapabilityState::Unknown => unknown += 1,
        }
    }
    let total = capable + unknown;
    if unknown == total {
        Fit {
            bucket: FitBucket::Unknown,
            score: 0,
            match_state: RequirementMatch::Unknown,
        }
    } else if unknown == 0 {
        Fit {
            bucket: FitBucket::Match,
            score: 100,
            match_state: RequirementMatch::Satisfied,
        }
    } else {
        Fit {
            bucket: FitBucket::Partial,
            score: ((capable * 100) / total) as u8,
            match_state: RequirementMatch::Unknown,
        }
    }
}

/// Aging advances one bucket per day, capped at four buckets. Saturating arithmetic keeps
/// future timestamps and very old tasks bounded and deterministic.
pub fn aged_score(fit: Fit, created_at: OffsetDateTime, now: OffsetDateTime) -> u8 {
    let age = now - created_at;
    let steps = (age.whole_seconds().max(0) / FIT_AGE_STEP.whole_seconds())
        .min(i64::from(FIT_MAX_AGE_BONUS)) as u8;
    fit.score.saturating_add(steps * 10).min(100)
}

/// Eligibility is evaluated before calling this comparator. Higher priority ranks first;
/// ties use higher aged fit, then older creation time, then stable ID ascending.
#[derive(Debug, Clone, Copy)]
pub struct RankedFit {
    pub fit: Fit,
    pub priority: i32,
    pub created_at: OffsetDateTime,
    pub stable_id: u64,
}

pub fn compare_ranked(a: &RankedFit, b: &RankedFit, now: OffsetDateTime) -> std::cmp::Ordering {
    b.priority
        .cmp(&a.priority)
        .then_with(|| {
            aged_score(b.fit, b.created_at, now).cmp(&aged_score(a.fit, a.created_at, now))
        })
        .then_with(|| a.created_at.cmp(&b.created_at))
        .then_with(|| a.stable_id.cmp(&b.stable_id))
}

/// The ordinary recommendation view omits unknown/low-fit candidates. Show-all restores
/// unknowns, but never explicit requirement failures or candidates that fail other hard gates.
pub fn include_candidate(hard_eligible: bool, fit: Fit, show_all: bool) -> bool {
    hard_eligible
        && fit.match_state != RequirementMatch::Incapable
        && (show_all || fit.bucket != FitBucket::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requirements() -> TaskRequirements {
        TaskRequirements::parse(&["rust".to_owned()]).unwrap()
    }

    #[test]
    fn explicit_incapable_is_excluded_but_unknown_stays_eligible() {
        let req = requirements();
        let rust = CapabilityId::parse("rust").unwrap();
        let incapable = BTreeMap::from([(rust.clone(), CapabilityState::Incapable)]);
        let unknown = BTreeMap::new();
        let incapable_fit = capability_fit(&req, &incapable);
        let unknown_fit = capability_fit(&req, &unknown);
        assert!(!include_candidate(true, incapable_fit, true));
        assert!(include_candidate(true, unknown_fit, true));
    }

    #[test]
    fn known_capable_fit_ranks_above_unknown() {
        let req = requirements();
        let rust = CapabilityId::parse("rust").unwrap();
        let capable = BTreeMap::from([(rust, CapabilityState::Capable)]);
        let now = OffsetDateTime::UNIX_EPOCH;
        let known = RankedFit {
            fit: capability_fit(&req, &capable),
            priority: 0,
            created_at: now,
            stable_id: 1,
        };
        let unknown = RankedFit {
            fit: capability_fit(&req, &BTreeMap::new()),
            priority: 0,
            created_at: now,
            stable_id: 2,
        };
        assert_eq!(
            compare_ranked(&known, &unknown, now),
            std::cmp::Ordering::Less
        );
    }
}
