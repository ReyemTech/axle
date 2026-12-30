//! Client commands that run on the user's machine (`axl install`, `axl login`, `axl logout`,
//! `axl service`).

pub mod account;
pub mod check;
pub(crate) mod check_client;
pub mod claude;
pub mod codex;
pub mod config;
pub mod copilot;
pub mod db;
pub mod doctor;
pub mod effects;
pub mod engine;
pub mod flow;
pub mod forward;
pub mod gemini;
pub mod git_guard;
pub mod github;
pub mod help;
pub mod host;
pub mod install;
pub mod login;
pub mod move_cmd;
pub mod node;
pub mod opencode;
pub mod prompt;
pub mod registry;
pub mod report;
pub mod reviewer;
pub mod server;
pub mod service;
pub mod sources;
pub mod status;
pub mod statusline;
pub mod ui;
pub mod uninstall;
pub mod upgrade;
pub mod wake;
pub mod watch;
pub mod worktree;

pub use install::{
    HarnessRow, InstallArgs, InstallEnv, InstallReport, Outcome, Prompt, ServiceFactory,
    TerminalPrompt, install,
};
pub use login::{LoginArgs, LoginHooks, LoginOutcome, login, login_with, logout};
pub use service::{ServiceAction, run as service};
pub use status::{StatusLine, StatusReport, status, status_with};
pub use uninstall::{UninstallArgs, uninstall};
