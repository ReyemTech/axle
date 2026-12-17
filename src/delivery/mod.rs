//! Delivery status: the pure rules for stages and PR links (no store, no IO; both stores'
//! guarded writes and the services call these), and the GitHub source that reads PR state.

pub mod engine;
pub mod followups;
pub mod github;
pub mod hunks;
pub mod install_state;
pub mod links;
pub mod patch;
pub mod regions;
pub mod seal;
pub mod signal;
pub mod stages;
