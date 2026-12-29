//! The `store` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../migrations.rs"]
mod migrations;
#[path = "../pg_rls.rs"]
mod pg_rls;
#[path = "../pg_round_trips.rs"]
mod pg_round_trips;
#[path = "../pg_teardown.rs"]
mod pg_teardown;
#[path = "../query_count.rs"]
mod query_count;
#[path = "../sqlite_cluster_locks.rs"]
mod sqlite_cluster_locks;
#[path = "../sqlite_scope_lint.rs"]
mod sqlite_scope_lint;
#[path = "../store_admin_grants.rs"]
mod store_admin_grants;
#[path = "../store_cache.rs"]
mod store_cache;
#[path = "../store_chat.rs"]
mod store_chat;
#[path = "../store_config_layers.rs"]
mod store_config_layers;
#[path = "../store_config_sources.rs"]
mod store_config_sources;
#[path = "../store_dispatch.rs"]
mod store_dispatch;
#[path = "../store_enroll.rs"]
mod store_enroll;
#[path = "../store_hosts.rs"]
mod store_hosts;
#[path = "../store_identity.rs"]
mod store_identity;
#[path = "../store_isolation/main.rs"]
mod store_isolation;
#[path = "../store_knowledge.rs"]
mod store_knowledge;
#[path = "../store_leader.rs"]
mod store_leader;
#[path = "../store_limits.rs"]
mod store_limits;
#[path = "../store_messages.rs"]
mod store_messages;
#[path = "../store_metrics.rs"]
mod store_metrics;
#[path = "../store_process_metrics.rs"]
mod store_process_metrics;
#[path = "../store_scope.rs"]
mod store_scope;
#[path = "../store_sessions_prune.rs"]
mod store_sessions_prune;
#[path = "../store_settings.rs"]
mod store_settings;
#[path = "../store_standing_jobs.rs"]
mod store_standing_jobs;
#[path = "../store_tokens.rs"]
mod store_tokens;
#[path = "../store_ui_sessions.rs"]
mod store_ui_sessions;
#[path = "../store_usage.rs"]
mod store_usage;
#[path = "../store_wake.rs"]
mod store_wake;
#[path = "../test_template.rs"]
mod test_template;
