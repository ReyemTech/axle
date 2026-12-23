//! The `client` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../adapter_codex.rs"]
mod adapter_codex;
#[path = "../adapter_copilot.rs"]
mod adapter_copilot;
#[path = "../adapter_opencode.rs"]
mod adapter_opencode;
#[path = "../adapters_claude.rs"]
mod adapters_claude;
#[path = "../bridge.rs"]
mod bridge;
#[path = "../bridge_models.rs"]
mod bridge_models;
#[path = "../bridge_reexec.rs"]
mod bridge_reexec;
#[path = "../client_config.rs"]
mod client_config;
#[path = "../credentials_wiring.rs"]
mod credentials_wiring;
#[path = "../daemon.rs"]
mod daemon;
#[path = "../driver_herdr.rs"]
mod driver_herdr;
#[path = "../driver_tmux.rs"]
mod driver_tmux;
#[path = "../git_guard.rs"]
mod git_guard;
#[path = "../hook.rs"]
mod hook;
#[path = "../hook_hermes.rs"]
mod hook_hermes;
#[path = "../hook_rewake.rs"]
mod hook_rewake;
#[path = "../hook_upgrade.rs"]
mod hook_upgrade;
#[path = "../install_antigravity.rs"]
mod install_antigravity;
#[path = "../install_claude_code.rs"]
mod install_claude_code;
#[path = "../install_codex.rs"]
mod install_codex;
#[path = "../install_codex_remote.rs"]
mod install_codex_remote;
#[path = "../install_copilot.rs"]
mod install_copilot;
#[path = "../install_core.rs"]
mod install_core;
#[path = "../install_cursor.rs"]
mod install_cursor;
#[path = "../install_devin.rs"]
mod install_devin;
#[path = "../install_gemini.rs"]
mod install_gemini;
#[path = "../install_grok.rs"]
mod install_grok;
#[path = "../install_hermes.rs"]
mod install_hermes;
#[path = "../install_kiro.rs"]
mod install_kiro;
#[path = "../install_mcp_only.rs"]
mod install_mcp_only;
#[path = "../install_openclaw.rs"]
mod install_openclaw;
#[path = "../install_opencode.rs"]
mod install_opencode;
#[path = "../install_openhands.rs"]
mod install_openhands;
#[path = "../install_refresh.rs"]
mod install_refresh;
#[path = "../install_script.rs"]
mod install_script;
#[path = "../node_exec.rs"]
mod node_exec;
#[path = "../statusline.rs"]
mod statusline;
#[path = "../watch.rs"]
mod watch;
