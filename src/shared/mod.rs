//! Items the client half (bridge, hook, CLI) and the server half both use. Everything here
//! compiles without the `server` feature; the server modules re-export these at their old
//! paths, so callers keep writing e.g. `mcp::SESSION_HEADER`.

pub mod account_limits;
pub mod archive_format;
pub mod backup;
pub mod catalog;
pub mod checks;
pub mod context;
pub mod fleet;
pub mod forge;
pub mod github_app_sync;
pub mod github_capability;
pub mod github_permissions;
pub mod handoff_text;
pub mod hunks;
pub mod labels;
pub mod limits;
pub mod links;
pub mod models;
pub mod plugin_installs;
pub mod protocol;
pub mod review;
pub mod seal;
pub mod signal;
pub mod stack;
pub mod text;
pub mod untrusted;
pub mod usage;
pub mod worktree;
