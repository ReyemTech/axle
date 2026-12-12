//! `axl github repos sync [--installation <id>] [--json]`: list the repositories of the
//! GitHub App installations bound to the server's scope and record them as projects
//! (`POST /v1/admin/github/repos/sync`, `service::forge_projects`).
//!
//! Prints one row per installation: what changed, and whether its listing was read to its
//! end. An incomplete listing (rate limit, failed page, more than 3,000 repositories) marked
//! nothing as no longer visible; run the command again later.

use serde::Deserialize;
use serde_json::json;

use super::{GithubEnv, OwnerClient, decode};
use crate::cli::flow::Level;
use crate::client::ClientError;
use crate::service::forge_projects::AccountReconcile;

pub struct ReposSyncArgs {
    /// Only this installation (its id).
    pub installation: Option<String>,
    /// Print the server's JSON answer.
    pub json: bool,
    /// Print the approval page instead of opening a browser.
    pub no_browser: bool,
}

#[derive(Debug, Deserialize)]
pub struct ReposSyncReport {
    pub accounts: Vec<AccountReconcile>,
}

impl ReposSyncReport {
    /// Whether every installation was listed to its end without an error.
    pub fn complete(&self) -> bool {
        self.accounts
            .iter()
            .all(|a| a.complete && a.error.is_none())
    }
}

/// Runs the sync and prints its report.
pub async fn repos_sync(
    env: &mut GithubEnv<'_>,
    args: ReposSyncArgs,
) -> Result<ReposSyncReport, ClientError> {
    let client = OwnerClient::connect(env, args.no_browser).await?;
    let path = "/v1/admin/github/repos/sync";
    let f = crate::cli::flow::current();
    let spinner = f.spinner("Listing the installations' repositories");
    let answer = client
        .post_waiting(
            path,
            &json!({ "installation": args.installation }),
            std::time::Duration::from_secs(320),
        )
        .await;
    let answer = match answer {
        Ok(a) => {
            spinner.stop("Listed the installations' repositories");
            a
        }
        Err(e) => {
            spinner.error("Could not list the installations' repositories");
            return Err(e);
        }
    };
    if args.json {
        let _ = writeln!(
            env.out,
            "{}",
            serde_json::to_string_pretty(&answer).unwrap_or_default()
        );
        return decode(path, answer);
    }
    let report: ReposSyncReport = decode(path, answer)?;
    print_table(env, &report);
    Ok(report)
}

fn print_table(env: &mut GithubEnv<'_>, report: &ReposSyncReport) {
    let f = crate::cli::flow::current();
    if report.accounts.is_empty() {
        f.say(
            env.out,
            Level::Info,
            "No GitHub App installation is bound to this server",
        );
        return;
    }
    let _ = writeln!(
        env.out,
        "{:<20} {:<12} {:>7} {:>6} {:>9} {:>5} {:>4} {:>7} {:>5}  LISTING",
        "ACCOUNT",
        "INSTALLATION",
        "CREATED",
        "LINKED",
        "REFRESHED",
        "GONE",
        "BACK",
        "RENAMED",
        "LOCAL"
    );
    for a in &report.accounts {
        let listing = match (&a.error, a.complete) {
            (Some(e), _) => format!("failed: {e}"),
            (None, true) => "complete".to_string(),
            (None, false) => "INCOMPLETE (nothing marked gone)".to_string(),
        };
        let _ = writeln!(
            env.out,
            "{:<20} {:<12} {:>7} {:>6} {:>9} {:>5} {:>4} {:>7} {:>5}  {listing}",
            a.account,
            a.installation,
            a.created,
            a.linked,
            a.refreshed,
            a.gone,
            a.back,
            a.renamed,
            a.skipped_local
        );
    }
    if !report.complete() {
        f.say(
            env.out,
            Level::Warning,
            "Some listings did not finish: their repositories keep their visibility until a \
             later sync reads them to the end",
        );
    }
}
