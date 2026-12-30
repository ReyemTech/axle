//! The `engine` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../engine_auto_merge.rs"]
mod engine_auto_merge;
#[path = "../engine_backfill.rs"]
mod engine_backfill;
#[path = "../engine_decide.rs"]
mod engine_decide;
#[path = "../engine_effects.rs"]
mod engine_effects;
#[path = "../engine_etags.rs"]
mod engine_etags;
#[path = "../engine_fleet_followups.rs"]
mod engine_fleet_followups;
#[path = "../engine_health.rs"]
mod engine_health;
#[path = "../engine_hints.rs"]
mod engine_hints;
#[path = "../engine_labels.rs"]
mod engine_labels;
#[path = "../engine_live.rs"]
mod engine_live;
#[path = "../engine_local_review.rs"]
mod engine_local_review;
#[path = "../engine_main_red.rs"]
mod engine_main_red;
#[path = "../engine_merge_queue.rs"]
mod engine_merge_queue;
#[path = "../engine_ownership.rs"]
mod engine_ownership;
#[path = "../engine_patch.rs"]
mod engine_patch;
#[path = "../engine_pr_checklist.rs"]
mod engine_pr_checklist;
#[path = "../engine_registry_remote.rs"]
mod engine_registry_remote;
#[path = "../engine_registry_rules.rs"]
mod engine_registry_rules;
#[path = "../engine_release_effects.rs"]
mod engine_release_effects;
#[path = "../engine_review_carry.rs"]
mod engine_review_carry;
#[path = "../engine_review_request.rs"]
mod engine_review_request;
#[path = "../engine_stack_order.rs"]
mod engine_stack_order;
