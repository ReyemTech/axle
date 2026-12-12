//! Where the engine's log lines go (stderr in `axl serve`; tests capture them). Lines never
//! hold a token: they are built from errors' own words and credential labels.

use std::sync::Arc;

pub type LogSink = Arc<dyn Fn(String) + Send + Sync>;

/// The default sink: `axl: github: …` on stderr.
pub fn stderr_log() -> LogSink {
    Arc::new(|line| eprintln!("axl: github: {line}"))
}
