//! `axl claude [--account <name>] [args…]`: start Claude Code on one of this machine's
//! accounts (`axl account`). A named account runs with `CLAUDE_CONFIG_DIR` set to its dir and
//! `AXL_ACCOUNT` to its name; every other argument goes to `claude` unchanged.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::accounts::{self, Harness};

/// Runs `claude` with the process environment and working directory.
pub async fn run(args: Vec<String>) -> ExitCode {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        eprintln!("axl claude: HOME is not set");
        return ExitCode::FAILURE;
    };
    let mut cmd = match command(&home, &args) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("axl claude: {e}");
            return ExitCode::FAILURE;
        }
    };
    match cmd.status().await {
        Ok(status) => match status.code() {
            Some(0) => ExitCode::SUCCESS,
            Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            None => ExitCode::FAILURE,
        },
        Err(error) => {
            eprintln!("axl claude: cannot start Claude Code: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Whether Claude Code is resuming a conversation (`--resume`, `-r`, `--continue`, `-c`),
/// which auto-switch never moves to another account.
fn is_resume(args: &[String]) -> bool {
    args.iter().take_while(|a| *a != "--").any(|a| {
        matches!(a.as_str(), "--resume" | "-r" | "--continue" | "-c") || a.starts_with("--resume=")
    })
}

/// The `claude` command for `args`, on the account they (or the default) choose.
fn command(home: &Path, args: &[String]) -> Result<tokio::process::Command, String> {
    let (flag, rest) = accounts::take_account_flag(args)?;
    let (account, note) = accounts::choose_launch(
        home,
        Harness::Claude,
        flag.as_deref(),
        is_resume(&rest),
        time::OffsetDateTime::now_utc(),
    )?;
    if let Some(note) = note {
        eprintln!("{note}");
    }
    if let Some(name) = &account {
        accounts::create(home, Harness::Claude, name)?;
    }
    let mut cmd = tokio::process::Command::new("claude");
    cmd.args(rest);
    accounts::apply(
        &mut cmd,
        &accounts::launch_env(home, Harness::Claude, account.as_deref()),
    );
    Ok(cmd)
}
