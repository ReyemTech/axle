//! The `store_ship` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../schedule_ticker.rs"]
mod schedule_ticker;
#[path = "../store_archive_merge.rs"]
mod store_archive_merge;
#[path = "../store_branch_hunks.rs"]
mod store_branch_hunks;
#[path = "../store_ci_episodes.rs"]
mod store_ci_episodes;
#[path = "../store_delivery.rs"]
mod store_delivery;
#[path = "../store_delivery_fold.rs"]
mod store_delivery_fold;
#[path = "../store_delivery_github.rs"]
mod store_delivery_github;
#[path = "../store_delivery_merges.rs"]
mod store_delivery_merges;
#[path = "../store_delivery_signals.rs"]
mod store_delivery_signals;
#[path = "../store_delivery_waits.rs"]
mod store_delivery_waits;
#[path = "../store_engine.rs"]
mod store_engine;
#[path = "../store_engine_sends.rs"]
mod store_engine_sends;
#[path = "../store_forge.rs"]
mod store_forge;
#[path = "../store_pr_queue.rs"]
mod store_pr_queue;
#[path = "../store_pr_reservations.rs"]
mod store_pr_reservations;
#[path = "../store_pr_stacks.rs"]
mod store_pr_stacks;
#[path = "../store_receiver.rs"]
mod store_receiver;
#[path = "../store_registry.rs"]
mod store_registry;
#[path = "../store_request_admission.rs"]
mod store_request_admission;
#[path = "../store_review_jobs.rs"]
mod store_review_jobs;
#[path = "../store_rollup.rs"]
mod store_rollup;
#[path = "../store_snapshot_merge.rs"]
mod store_snapshot_merge;
#[path = "../store_task_sources.rs"]
mod store_task_sources;
#[path = "../store_task_spans.rs"]
mod store_task_spans;
#[path = "../store_wake_fold.rs"]
mod store_wake_fold;
#[path = "../store_webhooks.rs"]
mod store_webhooks;
