//! The live wake adapters (wake-up spec, "Wake path, end to end (phase 1)"; harness
//! adapters design): one per harness that has a way to start a turn in an idle session from
//! outside. A harness without one keeps `NoneAdapter` and is never reserved for a wake.

pub mod claude;
pub mod codex;

use std::path::PathBuf;

use super::Config;
use super::project::Env;
use super::wake::{NoneAdapter, WakeAdapter};

pub use claude::ClaudeSocketAdapter;
pub use codex::CodexAdapter;

/// The adapter for this bridge's harness. `harness_pid` is the bridge's parent, the
/// harness process whose hooks write `<pid>.wake.json`.
pub fn select_adapter(config: &Config, env: &Env, harness_pid: u32) -> Box<dyn WakeAdapter> {
    match (config.harness.as_str(), &config.home) {
        ("claude-code", Some(home)) => Box::new(ClaudeSocketAdapter::new(
            home.clone(),
            harness_pid,
            config.session_id,
            claude::EnvSocket::from_env(env),
        )),
        ("codex", Some(home)) => Box::new(CodexAdapter::new(
            codex::find_codex(env.get("PATH")),
            home.clone(),
            harness_pid,
            config.session_id,
            env,
        )),
        _ => Box::new(NoneAdapter),
    }
}

/// `path` as given, when it is absolute; a relative socket path is not trusted.
fn absolute(path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path);
    path.is_absolute().then_some(path)
}
