//! The `delivery` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../delivery_merge.rs"]
mod delivery_merge;
#[path = "../delivery_merge_guard.rs"]
mod delivery_merge_guard;
#[path = "../delivery_nudge.rs"]
mod delivery_nudge;
#[path = "../delivery_release_settings.rs"]
mod delivery_release_settings;
#[path = "../delivery_signals.rs"]
mod delivery_signals;
#[path = "../delivery_stuck.rs"]
mod delivery_stuck;
#[path = "../engine_api.rs"]
mod engine_api;
#[path = "../engine_auto_merge_live.rs"]
mod engine_auto_merge_live;
#[path = "../engine_extend.rs"]
mod engine_extend;
#[path = "../engine_followups.rs"]
mod engine_followups;
#[path = "../engine_github.rs"]
mod engine_github;
#[path = "../engine_observe.rs"]
mod engine_observe;
#[path = "../engine_owner_merge.rs"]
mod engine_owner_merge;
#[path = "../engine_project.rs"]
mod engine_project;
#[path = "../engine_runner.rs"]
mod engine_runner;
#[path = "../fleet_credentials.rs"]
mod fleet_credentials;
#[path = "../forge_credentials_service.rs"]
mod forge_credentials_service;
#[path = "../forge_projects_service.rs"]
mod forge_projects_service;
#[path = "../forge_status.rs"]
mod forge_status;
#[path = "../github_admin.rs"]
mod github_admin;
#[path = "../github_app.rs"]
mod github_app;
#[path = "../github_client.rs"]
mod github_client;
#[path = "../github_event_rules.rs"]
mod github_event_rules;
#[path = "../github_rebuild.rs"]
mod github_rebuild;
#[path = "../github_resolver.rs"]
mod github_resolver;
#[path = "../github_stacks.rs"]
mod github_stacks;
#[path = "../github_task_sources.rs"]
mod github_task_sources;
#[path = "../github_verify.rs"]
mod github_verify;
#[path = "../review_thread_reply.rs"]
mod review_thread_reply;
