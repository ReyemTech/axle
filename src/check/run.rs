//! Runs one rule's command: `sh -c <run>` in the repository root, in its own process group,
//! with the changed files in `AXL_CHANGED_FILES`, killed (the whole group) at its timeout.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;

use super::{CHANGED_FILES_ENV, Rule};

/// The most output kept per rule (its end).
const OUTPUT_KEEP: usize = 4000;
/// How long to wait for the rest of the output once the command has exited: a background
/// process it left running (or one that left its group) may still hold the pipe.
const DRAIN: Duration = Duration::from_secs(1);

/// How one command ran.
#[derive(Debug)]
pub struct Ran {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub duration: Duration,
    /// The end of stdout and stderr, interleaved as written.
    pub output: String,
}

impl Ran {
    pub fn passed(&self) -> bool {
        self.success && !self.timed_out
    }
}

/// Runs `rule` in `root`. A command that cannot start counts as failed, with the error as
/// its output.
pub async fn run(root: &Path, rule: &Rule, changed: &[String]) -> Ran {
    let started = Instant::now();
    let failed = |output: String| Ran {
        exit_code: None,
        success: false,
        timed_out: false,
        duration: started.elapsed(),
        output,
    };
    let mut child = match tokio::process::Command::new("sh")
        .arg("-c")
        // stderr joins stdout, so the output keeps its order.
        .arg(format!("exec 2>&1\n{}", rule.run))
        .current_dir(root)
        .env(CHANGED_FILES_ENV, changed.join("\n"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return failed(format!("could not start sh: {e}")),
    };
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf).await;
        buf
    });
    let (status, timed_out) = match tokio::time::timeout(rule.timeout, child.wait()).await {
        Ok(status) => (status.ok(), false),
        Err(_) => {
            if let Some(pid) = child.id().and_then(|p| i32::try_from(p).ok()) {
                // SAFETY: kill(2) with a negative pid signals that process group; the group
                // is the child's own (`process_group(0)`).
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            (child.wait().await.ok(), true)
        }
    };
    let buf = tokio::time::timeout(DRAIN, reader)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let mut output = tail(&String::from_utf8_lossy(&buf));
    if timed_out {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!("timed out after {} s", rule.timeout.as_secs()));
    }
    Ran {
        exit_code: if timed_out {
            None
        } else {
            status.and_then(|s| s.code())
        },
        success: status.is_some_and(|s| s.success()),
        timed_out,
        duration: started.elapsed(),
        output,
    }
}

/// The last [`OUTPUT_KEEP`] bytes of `s` (at a char boundary), trimmed.
fn tail(s: &str) -> String {
    let s = s.trim();
    let mut start = s.len().saturating_sub(OUTPUT_KEEP);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}
