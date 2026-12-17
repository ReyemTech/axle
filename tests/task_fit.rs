use std::collections::BTreeMap;

use axle_mcp::service::task_fit::{
    CapabilityState, FitBucket, RankedFit, aged_score, capability_fit, compare_ranked,
    include_candidate,
};
use axle_mcp::store::tasks::{CapabilityId, TaskRequirements, TaskSize};
use time::OffsetDateTime;

fn req(ids: &[&str]) -> TaskRequirements {
    TaskRequirements::parse(&ids.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
}

#[test]
fn size_order_and_legacy_default_are_fixed() {
    assert!(TaskSize::Xs < TaskSize::S && TaskSize::S < TaskSize::M);
    assert!(TaskSize::M < TaskSize::L && TaskSize::L < TaskSize::Xl);
    assert_eq!(TaskSize::default(), TaskSize::M);
}

#[test]
fn capability_ids_and_lists_are_bounded_and_canonical() {
    assert!(CapabilityId::parse("rust.async").is_ok());
    for invalid in ["", "Rust", "-bad", "has space", "é"] {
        assert!(CapabilityId::parse(invalid).is_err(), "{invalid}");
    }
    assert!(CapabilityId::parse(&"a".repeat(65)).is_err());
    let parsed = req(&["rust", "rust", "git"]);
    assert_eq!(parsed.as_slice().len(), 2);
    let too_many = (0..65).map(|i| format!("cap{i}")).collect::<Vec<_>>();
    assert!(TaskRequirements::parse(&too_many).is_err());
}

#[test]
fn capable_unknown_and_incapable_have_distinct_semantics() {
    let requirements = req(&["rust", "git"]);
    let rust = CapabilityId::parse("rust").unwrap();
    let git = CapabilityId::parse("git").unwrap();
    let mut profile = BTreeMap::new();
    profile.insert(rust.clone(), CapabilityState::Capable);
    let partial = capability_fit(&requirements, &profile);
    assert_eq!(partial.bucket, FitBucket::Partial);
    assert_eq!(partial.score, 50);
    profile.insert(git.clone(), CapabilityState::Capable);
    assert_eq!(capability_fit(&requirements, &profile).score, 100);
    profile.insert(git, CapabilityState::Incapable);
    assert_eq!(
        capability_fit(&requirements, &profile).match_state,
        axle_mcp::service::task_fit::RequirementMatch::Incapable
    );
    assert_eq!(
        capability_fit(&req(&["unknown"]), &BTreeMap::new()).score,
        0
    );
}

#[test]
fn aging_is_bounded_and_ranking_ties_are_stable() {
    let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(100);
    // Exactly 256 days catches a wrapping `as u8` before the age cap is applied.
    let old = now - time::Duration::days(256);
    let fit = capability_fit(&req(&["unknown"]), &BTreeMap::new());
    assert_eq!(aged_score(fit, old, now), 40);
    assert_eq!(aged_score(fit, now + time::Duration::days(1), now), 0);
    let a = RankedFit {
        fit,
        priority: 1,
        created_at: old,
        stable_id: 2,
    };
    let b = RankedFit {
        fit,
        priority: 1,
        created_at: old,
        stable_id: 1,
    };
    assert_eq!(compare_ranked(&a, &b, now), std::cmp::Ordering::Greater);
}

#[test]
fn show_all_keeps_hard_gate_and_includes_lower_fit() {
    let low_fit = capability_fit(&req(&["x"]), &BTreeMap::new());
    assert!(include_candidate(true, low_fit, true));
    assert!(!include_candidate(true, low_fit, false));
    assert!(!include_candidate(false, low_fit, true));
    let incapable = capability_fit(
        &req(&["x"]),
        &[(
            CapabilityId::parse("x").unwrap(),
            CapabilityState::Incapable,
        )]
        .into_iter()
        .collect(),
    );
    assert!(!include_candidate(true, incapable, true));
}
