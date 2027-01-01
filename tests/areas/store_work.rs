//! The `store_work` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../question_settlement.rs"]
mod question_settlement;
#[path = "../source_bumps.rs"]
mod source_bumps;
#[path = "../store_archive.rs"]
mod store_archive;
#[path = "../store_auto_complete.rs"]
mod store_auto_complete;
#[path = "../store_autonomy.rs"]
mod store_autonomy;
#[path = "../store_backlog.rs"]
mod store_backlog;
#[path = "../store_batch_reads.rs"]
mod store_batch_reads;
#[path = "../store_blocked.rs"]
mod store_blocked;
#[path = "../store_blocked_by.rs"]
mod store_blocked_by;
#[path = "../store_claimable.rs"]
mod store_claimable;
#[path = "../store_delegations.rs"]
mod store_delegations;
#[path = "../store_dependency_notices.rs"]
mod store_dependency_notices;
#[path = "../store_dependency_until.rs"]
mod store_dependency_until;
#[path = "../store_done_ack.rs"]
mod store_done_ack;
#[path = "../store_file_reservations.rs"]
mod store_file_reservations;
#[path = "../store_fleet.rs"]
mod store_fleet;
#[path = "../store_fleet_credentials.rs"]
mod store_fleet_credentials;
#[path = "../store_handoffs.rs"]
mod store_handoffs;
#[path = "../store_links.rs"]
mod store_links;
#[path = "../store_local_projects.rs"]
mod store_local_projects;
#[path = "../store_needs_you.rs"]
mod store_needs_you;
#[path = "../store_options.rs"]
mod store_options;
#[path = "../store_plan.rs"]
mod store_plan;
#[path = "../store_plugin_installs.rs"]
mod store_plugin_installs;
#[path = "../store_project_activity.rs"]
mod store_project_activity;
#[path = "../store_projects.rs"]
mod store_projects;
#[path = "../store_reservations.rs"]
mod store_reservations;
#[path = "../store_source_updates.rs"]
mod store_source_updates;
#[path = "../store_sources.rs"]
mod store_sources;
#[path = "../store_task_flow.rs"]
mod store_task_flow;
#[path = "../store_tasks.rs"]
mod store_tasks;
#[path = "../store_workspace.rs"]
mod store_workspace;
