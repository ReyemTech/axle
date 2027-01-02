//! The `server` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../api_sizing.rs"]
mod api_sizing;
#[path = "../config_sync.rs"]
mod config_sync;
#[path = "../event_sinks.rs"]
mod event_sinks;
#[path = "../events.rs"]
mod events;
#[path = "../handoff_service.rs"]
mod handoff_service;
#[path = "../heartbeat_calls.rs"]
mod heartbeat_calls;
#[path = "../http_admin.rs"]
mod http_admin;
#[path = "../http_backup.rs"]
mod http_backup;
#[path = "../http_delivery.rs"]
mod http_delivery;
#[path = "../http_enroll.rs"]
mod http_enroll;
#[path = "../http_fleet.rs"]
mod http_fleet;
#[path = "../http_forge_webhook.rs"]
mod http_forge_webhook;
#[path = "../http_hosts.rs"]
mod http_hosts;
#[path = "../http_operator.rs"]
mod http_operator;
#[path = "../http_operator_board.rs"]
mod http_operator_board;
#[path = "../http_operator_merge.rs"]
mod http_operator_merge;
#[path = "../http_review_jobs.rs"]
mod http_review_jobs;
#[path = "../http_sources.rs"]
mod http_sources;
#[path = "../http_starting.rs"]
mod http_starting;
#[path = "../http_task_hook.rs"]
mod http_task_hook;
#[path = "../http_usage.rs"]
mod http_usage;
#[path = "../http_v1.rs"]
mod http_v1;
#[path = "../http_version.rs"]
mod http_version;
#[path = "../idle_polls.rs"]
mod idle_polls;
#[path = "../knowledge_embeddings.rs"]
mod knowledge_embeddings;
#[path = "../knowledge_tools.rs"]
mod knowledge_tools;
#[path = "../leader_lease.rs"]
mod leader_lease;
#[path = "../mcp_annotations.rs"]
mod mcp_annotations;
#[path = "../mcp_proxy.rs"]
mod mcp_proxy;
#[path = "../mcp_stateless.rs"]
mod mcp_stateless;
#[path = "../mcp_tools.rs"]
mod mcp_tools;
#[path = "../metrics.rs"]
mod metrics;
#[path = "../registry_service.rs"]
mod registry_service;
#[path = "../serve_supervisor.rs"]
mod serve_supervisor;
#[path = "../server_builder/main.rs"]
mod server_builder;
#[path = "../service_process_metrics.rs"]
mod service_process_metrics;
#[path = "../service_sizing.rs"]
mod service_sizing;
#[path = "../stalls.rs"]
mod stalls;
#[path = "../supervise.rs"]
mod supervise;
#[path = "../task_fit.rs"]
mod task_fit;
#[path = "../task_priority.rs"]
mod task_priority;
#[path = "../untrusted_frames.rs"]
mod untrusted_frames;
#[path = "../untrusted_inputs.rs"]
mod untrusted_inputs;
#[path = "../worktree_cleanup_evidence.rs"]
mod worktree_cleanup_evidence;
