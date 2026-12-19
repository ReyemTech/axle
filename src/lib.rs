//! Axle: MCP coordination server for coding agents.

#[cfg(test)]
#[path = "../tests/common/fake_bin.rs"]
pub(crate) mod test_fake_bin;

pub mod archive;
pub mod bridge;
pub mod check;
pub mod cli;
pub mod client;
pub mod clock;
pub mod config;
pub mod daemon;
pub mod delivery;
pub mod domain;
pub mod embed;
pub mod events;
pub mod health;
pub mod hook;
pub mod http;
pub mod install;
pub mod latest_release;
pub mod mcp;
pub mod metrics;
pub mod schedule;
pub mod service;
pub mod session_mode;
pub mod settings;
pub mod statusline;
pub mod store;
pub mod supervise;
pub mod ui;
pub mod usage;
pub mod version;
