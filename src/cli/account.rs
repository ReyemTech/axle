//! `axl account add|list|remove|default`: this machine's subscription accounts per harness
//! (see [`crate::accounts`]). Sign-in is always the harness's own login, run with the
//! account dir as its config dir; Axle never reads or copies the credentials it writes.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::accounts::{self, Harness};

#[derive(Debug, Clone, clap::Args)]
pub struct AccountArgs {
    #[command(subcommand)]
    command: AccountCommand,
}

#[derive(Debug, Clone, clap::Subcommand)]
enum AccountCommand {
    /// Create (or sign in again to) a named account and run the harness's own login inside
    /// it: `claude auth login --claudeai` or `codex login`. Extra arguments after `--` go to
    /// that login (e.g. `-- --device-auth` for Codex on a headless host)
    Add {
        /// claude or codex
        harness: String,
        /// The account name: a-z, 0-9, - and _
        name: String,
        /// Extra arguments for the harness's login
        #[arg(last = true)]
        login_args: Vec<String>,
    },
    /// List the accounts on this machine, with their sign-in state
    List,
    /// Sign a named account out (through the harness) and delete its dir
    Remove {
        harness: String,
        name: String,
        /// Confirm the removal
        #[arg(long)]
        yes: bool,
    },
    /// The account a launch without --account uses (`default` is the harness's normal login)
    Default { harness: String, name: String },
    /// Opt-in, off by default: a fresh `axl claude` or `axl codex` without --account whose
    /// default account is at a limit starts on an account with known headroom instead
    AutoSwitch {
        /// on or off
        state: String,
    },
}

/// Shown when auto-switch is turned on.
pub const AUTO_SWITCH_WARNING: &str = "Warning: rotating subscriptions to get past usage limits may break the provider's terms. OpenAI's business terms ban configuring the service to avoid usage limits, and Anthropic's plan limits assume ordinary, individual use. You accept that risk by turning this on.";

pub async fn run(args: AccountArgs) -> ExitCode {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        eprintln!("axl account: HOME is not set");
        return ExitCode::FAILURE;
    };
    let path = std::env::var_os("PATH");
    match dispatch(
        &home,
        path.as_deref().and_then(|p| p.to_str()),
        args.command,
    )
    .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("axl account: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The harness program: Codex is found the way `axl codex` finds it.
fn program(h: Harness, path: Option<&str>) -> PathBuf {
    match h {
        Harness::Claude => PathBuf::from("claude"),
        Harness::Codex => crate::bridge::adapters::codex::find_codex(path),
    }
}

/// Runs the harness with `args` on the named account's dir.
async fn run_in(
    home: &Path,
    h: Harness,
    name: &str,
    path: Option<&str>,
    args: &[&str],
    extra: &[String],
) -> Result<std::process::ExitStatus, String> {
    let bin = program(h, path);
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(args).args(extra);
    accounts::apply(&mut cmd, &accounts::launch_env(home, h, Some(name)));
    cmd.status()
        .await
        .map_err(|e| format!("cannot start {}: {e}", bin.display()))
}

async fn dispatch(home: &Path, path: Option<&str>, cmd: AccountCommand) -> Result<(), String> {
    match cmd {
        AccountCommand::Add {
            harness,
            name,
            login_args,
        } => {
            let h = Harness::parse(&harness)?;
            let dir = accounts::create(home, h, &name)?;
            println!("Account {} {name}: {}", h.name(), dir.display());
            let status = run_in(home, h, &name, path, h.login_args(), &login_args).await?;
            if !status.success() {
                return Err(format!(
                    "the {} login did not finish ({status}); run `axl account add {} {name}` again",
                    h.name(),
                    h.name()
                ));
            }
            println!(
                "Signed in. Start it with `axl {} --account {name}`.",
                h.name()
            );
            Ok(())
        }
        AccountCommand::List => {
            let settings = accounts::load(home);
            let mut any = false;
            for h in Harness::ALL {
                let default = settings.default.get(h.name());
                for name in accounts::list(home, h) {
                    any = true;
                    let dir = accounts::account_dir(home, h, &name);
                    let state = if h.signed_in(&dir) {
                        "signed in"
                    } else {
                        "signed out"
                    };
                    let mark = if default == Some(&name) {
                        "  (default)"
                    } else {
                        ""
                    };
                    let last = accounts::reading_summary(home, h, Some(&name))
                        .map(|r| format!("  last reading: {r}"))
                        .unwrap_or_default();
                    println!("{}  {name}  {state}{mark}{last}", h.name());
                }
            }
            if !any {
                println!("No accounts yet; add one with `axl account add claude|codex <name>`.");
            }
            let on = if settings.auto_switch { "on" } else { "off" };
            println!("Auto-switch: {on}");
            Ok(())
        }
        AccountCommand::Remove { harness, name, yes } => {
            let h = Harness::parse(&harness)?;
            let dir = accounts::account_dir(home, h, &name);
            if !accounts::valid_name(&name) || !dir.is_dir() {
                return Err(format!("no {} account `{name}`", h.name()));
            }
            if !yes {
                return Err(format!(
                    "this signs {} account `{name}` out and deletes {}; pass --yes to go ahead",
                    h.name(),
                    dir.display()
                ));
            }
            // Sign out through the harness first, so a keychain entry goes too.
            if let Err(e) = run_in(home, h, &name, path, h.logout_args(), &[]).await {
                eprintln!("axl account: {e}; deleting the dir anyway");
            }
            // Removes the links themselves, never what they point to.
            std::fs::remove_dir_all(&dir)
                .map_err(|e| format!("cannot delete {}: {e}", dir.display()))?;
            let mut settings = accounts::load(home);
            if settings.default.get(h.name()) == Some(&name) {
                settings.default.remove(h.name());
                accounts::save(home, &settings)?;
            }
            println!("Removed {} account {name}.", h.name());
            Ok(())
        }
        AccountCommand::Default { harness, name } => {
            let h = Harness::parse(&harness)?;
            let mut settings = accounts::load(home);
            if name == accounts::DEFAULT {
                settings.default.remove(h.name());
            } else {
                accounts::choose(home, h, Some(&name))?;
                settings.default.insert(h.name().to_string(), name.clone());
            }
            accounts::save(home, &settings)?;
            println!("{} launches now use account {name}.", h.name());
            Ok(())
        }
        AccountCommand::AutoSwitch { state } => {
            let on = match state.as_str() {
                "on" => true,
                "off" => false,
                other => return Err(format!("auto-switch takes on or off, not `{other}`")),
            };
            let mut settings = accounts::load(home);
            settings.auto_switch = on;
            accounts::save(home, &settings)?;
            if on {
                eprintln!("{AUTO_SWITCH_WARNING}");
            }
            println!("Auto-switch is {state}.");
            Ok(())
        }
    }
}
