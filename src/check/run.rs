//! Runs one rule's command: `sh -c <run>` in the repository root, in its own process group,
//! with the changed files in `AXL_CHANGED_FILES`, killed (the whole group) at its timeout.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::{CHANGED_FILES_ENV, CHANGED_FILES_FILE_ENV, Rule};

/// The most output kept per rule (its end).
const OUTPUT_KEEP: usize = 4000;
/// The largest `AXL_CHANGED_FILES` set; past it only `AXL_CHANGED_FILES_FILE` is, since an
/// environment string over 128 KiB fails `execve` on Linux.
const ENV_MAX: usize = 64 * 1024;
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
    /// Explicit test counts seen anywhere in the output, before the diagnostic tail is trimmed.
    pub test_counts: TestCounts,
}

/// Test-count evidence from Cargo's test harness output. `running` and `test result` repeat
/// the same count, so the former wins when present; summaries are a fallback.
#[derive(Debug, Default)]
pub struct TestCounts {
    running_lines: usize,
    running_total: u64,
    summary_lines: usize,
    summary_total: u64,
}

impl TestCounts {
    pub fn is_explicit_zero(&self) -> bool {
        if self.running_lines > 0 {
            self.running_total == 0
        } else {
            self.summary_lines > 0 && self.summary_total == 0
        }
    }
}

fn count_test_line(counts: &mut TestCounts, line: &str) {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix("running ")
        && let Some((number, suffix)) = rest.split_once(' ')
        && suffix.starts_with("test")
        && let Ok(number) = number.parse::<u64>()
    {
        counts.running_lines += 1;
        counts.running_total = counts.running_total.saturating_add(number);
        return;
    }
    let Some(summary) = line.strip_prefix("test result:") else {
        return;
    };
    let words: Vec<&str> = summary.split_whitespace().collect();
    let mut total = 0u64;
    let mut has_count = false;
    for pair in words.windows(2) {
        if ["passed;", "failed;", "ignored;", "measured;"].contains(&pair[1])
            && let Ok(number) = pair[0].parse::<u64>()
        {
            total = total.saturating_add(number);
            has_count = true;
        }
    }
    if has_count {
        counts.summary_lines += 1;
        counts.summary_total = counts.summary_total.saturating_add(total);
    }
}

impl Ran {
    pub fn passed(&self) -> bool {
        self.success && !self.timed_out
    }
}

/// Runs `cmd`, `rule`'s command, in `root`; `files` holds the changed files, one per line (`None` when it
/// could not be written: the list then always goes in the environment). A command that
/// cannot start counts as failed, with the error as its output.
pub async fn run(
    root: &Path,
    rule: &Rule,
    cmd_line: &str,
    changed: &str,
    files: Option<&Path>,
    stop: &mut Stop,
) -> Ran {
    let started = Instant::now();
    let failed = |output: String| Ran {
        exit_code: None,
        success: false,
        timed_out: false,
        duration: started.elapsed(),
        output,
        test_counts: TestCounts::default(),
    };
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        // stderr joins stdout, so the output keeps its order.
        .arg(format!("exec 2>&1\n{cmd_line}"))
        .current_dir(root)
        .env_remove(CHANGED_FILES_FILE_ENV)
        .env_remove(CHANGED_FILES_ENV);
    if let Some(files) = files {
        cmd.env(CHANGED_FILES_FILE_ENV, files);
    }
    if files.is_none() || changed.len() <= ENV_MAX {
        cmd.env(CHANGED_FILES_ENV, changed);
    }
    let mut child = match cmd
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
    // Keeps only the end of the output, so a flood cannot exhaust memory.
    let reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut counts = TestCounts::default();
        let mut line = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            for byte in &chunk[..n] {
                if *byte == b'\n' {
                    count_test_line(&mut counts, &String::from_utf8_lossy(&line));
                    line.clear();
                } else if line.len() < 256 {
                    line.push(*byte);
                }
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > 2 * OUTPUT_KEEP {
                buf.drain(..buf.len() - OUTPUT_KEEP);
            }
        }
        if !line.is_empty() {
            count_test_line(&mut counts, &String::from_utf8_lossy(&line));
        }
        (buf, counts)
    });
    let pid = child.id().and_then(|p| i32::try_from(p).ok());
    let (status, timed_out) = tokio::select! {
        waited = tokio::time::timeout(rule.timeout, child.wait()) => match waited {
            Ok(status) => {
                // Background processes the command left behind would hold the pipe (and
                // run on). shortcut: the leader is already reaped, so in theory its pid
                // could be reused as another group's id; the window is microseconds after
                // a pid wrap.
                kill_group(pid);
                (status.ok(), false)
            }
            Err(_) => {
                kill_group(pid);
                (child.wait().await.ok(), true)
            }
        },
        code = stop.recv() => {
            kill_group(pid);
            let _ = child.wait().await;
            if let Some(files) = files {
                let _ = std::fs::remove_file(files);
            }
            // An interrupted check is not a pass: exit as the signal's default action would.
            eprintln!("axl check: interrupted; `{}` stopped", rule.id);
            std::process::exit(code);
        }
    };
    let (buf, test_counts) = tokio::time::timeout(DRAIN, reader)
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
        test_counts,
    }
}

/// SIGINT and SIGTERM during a check. The rule's own process group never sees the
/// terminal's Ctrl-C, so axl has to stop it. Made once, before the first rule, so a signal
/// that lands between rules stops the next one.
pub struct Stop {
    int: Option<Signal>,
    term: Option<Signal>,
    // A closed terminal (SIGHUP) or Ctrl-\ (SIGQUIT) must not leave a rule or reviewer group
    // running either: it is no longer in axl's group.
    hup: Option<Signal>,
    quit: Option<Signal>,
}

impl Stop {
    pub fn listen() -> Self {
        Stop {
            int: signal(SignalKind::interrupt()).ok(),
            term: signal(SignalKind::terminate()).ok(),
            hup: signal(SignalKind::hangup()).ok(),
            quit: signal(SignalKind::quit()).ok(),
        }
    }

    /// The exit code for the first signal: 128 + its number (130 SIGINT, 143 SIGTERM, 129
    /// SIGHUP, 131 SIGQUIT).
    pub(super) async fn recv(&mut self) -> i32 {
        async fn on(sig: &mut Option<Signal>) {
            match sig {
                Some(s) => {
                    s.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            () = on(&mut self.int) => 130,
            () = on(&mut self.term) => 143,
            () = on(&mut self.hup) => 129,
            () = on(&mut self.quit) => 131,
        }
    }
}

/// SIGKILLs the command's process group (its own, from `process_group(0)`).
pub(super) fn kill_group(pid: Option<i32>) {
    if let Some(pid) = pid {
        // SAFETY: kill(2) with a negative pid signals that process group and nothing else.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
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
