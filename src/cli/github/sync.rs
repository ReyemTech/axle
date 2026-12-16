//! `axl github app sync [--check] [--no-browser] [--webhook-url URL]`: bring the server's
//! GitHub App in line with Axle's manifest (`delivery::github::app_sync`).
//!
//! The server reads the App with its JWT (`POST /v1/admin/github/app/sync`) and pushes
//! webhook drift itself (`PATCH /app/hook/config`). GitHub has no API that changes an
//! App's permissions or events, so for those the command opens the App's **Permissions &
//! events** page, waits for Enter, checks again, then opens each installation's settings
//! page where its admin accepts the new permissions, and checks once more.
//!
//! `--check` changes nothing and opens nothing: exit 0 in sync, [`DRIFT_EXIT`] on drift.

use serde_json::json;

use super::{GithubEnv, OwnerClient, decode, usage};
use crate::cli::flow::Level;
use crate::client::ClientError;
use crate::service::forge_status::GithubInfo;
use crate::service::github_app_sync::AppSyncReport;

/// The exit code of `axl github app sync` (and of `app create` handing off to it) when the
/// App is still out of sync.
pub const DRIFT_EXIT: u8 = 3;

pub struct AppSyncArgs {
    /// Print the pages instead of opening a browser.
    pub no_browser: bool,
    /// Change nothing, open nothing; report the drift.
    pub check: bool,
    /// The webhook URL to keep (default the server's `AXL_GITHUB_WEBHOOK_URL`, else
    /// `AXL_PUBLIC_URL` + webhook path).
    pub webhook_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSyncOutcome {
    /// The last check.
    pub report: AppSyncReport,
}

impl AppSyncOutcome {
    pub fn in_sync(&self) -> bool {
        self.report.in_sync()
    }
}

async fn read(
    client: &OwnerClient,
    webhook_url: Option<&str>,
    apply: bool,
) -> Result<AppSyncReport, ClientError> {
    let path = "/v1/admin/github/app/sync";
    let answer = client
        .post_waiting(
            path,
            &json!({ "webhook_url": webhook_url, "apply": apply }),
            std::time::Duration::from_secs(45),
        )
        .await?;
    decode(path, answer)
}

fn print_missing(env: &mut GithubEnv<'_>, report: &AppSyncReport) {
    let f = crate::cli::flow::current();
    f.say(
        env.out,
        Level::Warning,
        format!(
            "GitHub App {} is missing {} setting{}:",
            report.slug,
            report.missing_count(),
            if report.missing_count() == 1 { "" } else { "s" }
        ),
    );
    for line in report.lines() {
        f.say(env.out, Level::Info, format!("  - {line}"));
    }
    if report.diff.needs_owner() {
        f.say(
            env.out,
            Level::Info,
            format!("App settings: {}", report.permissions_url),
        );
    }
    for i in &report.installations {
        f.say(
            env.out,
            Level::Info,
            format!("Installation on {}: {}", i.account, i.url),
        );
    }
}

/// Waits for Enter when someone can press it.
fn wait(env: &GithubEnv<'_>, prompt: &str) {
    if env.hooks.terminal() {
        env.hooks.wait_enter(prompt);
    }
}

pub async fn app_sync(
    env: &mut GithubEnv<'_>,
    args: AppSyncArgs,
) -> Result<AppSyncOutcome, ClientError> {
    let client = OwnerClient::connect(env, args.no_browser).await?;
    let info: GithubInfo = decode("/v1/admin/github", client.get("/v1/admin/github").await?)?;
    if info.app.is_none() {
        return Err(usage(match info.app_error {
            Some(e) => format!("the server cannot read its GitHub App: {e}"),
            None => {
                "this server has no GitHub App; create one with axl github app create".to_string()
            }
        }));
    }
    let out = sync_with(env, &client, args).await?;
    crate::cli::flow::current().say(
        env.out,
        Level::Info,
        "This syncs the App's settings; to import its repositories as projects, run \
         axl github repos sync",
    );
    Ok(out)
}

/// The sync, over a connected owner client (`app create` hands off here).
pub(super) async fn sync_with(
    env: &mut GithubEnv<'_>,
    client: &OwnerClient,
    args: AppSyncArgs,
) -> Result<AppSyncOutcome, ClientError> {
    let f = crate::cli::flow::current();
    let hook = args.webhook_url.as_deref();
    let spinner = f.spinner("Reading the GitHub App's settings");
    let mut report = match read(client, hook, !args.check).await {
        Ok(r) => {
            spinner.stop("Read the GitHub App's settings");
            r
        }
        Err(e) => {
            spinner.error("Could not read the GitHub App's settings");
            return Err(e);
        }
    };
    for c in &report.pushed {
        f.say(env.out, Level::Success, format!("Updated {}", c.words()));
    }
    if report.webhook_url.is_none() {
        f.say(
            env.out,
            Level::Info,
            "The webhook URL was not checked: the server has no AXL_GITHUB_WEBHOOK_URL or \
             AXL_PUBLIC_URL; pass --webhook-url to set it",
        );
    }
    if report.in_sync() {
        f.say(
            env.out,
            Level::Success,
            format!("GitHub App {} is in sync", report.slug),
        );
        return Ok(AppSyncOutcome { report });
    }
    print_missing(env, &report);
    if args.check {
        return Ok(AppSyncOutcome { report });
    }
    if report.diff.needs_owner() {
        f.say(
            env.out,
            Level::Step,
            format!(
                "GitHub has no API for an App's permissions and events: add the ones above on \
                 the App's Permissions & events page and click Save changes: {}",
                report.permissions_url
            ),
        );
        env.hooks.open_url(&report.permissions_url, args.no_browser);
        wait(env, "Press Enter once you have saved the App's changes");
        report = read(client, hook, false).await?;
    }
    if !report.diff.needs_owner() && !report.installations.is_empty() {
        for i in &report.installations {
            f.say(
                env.out,
                Level::Step,
                format!(
                    "Accept the new permissions on {}'s installation (Review request): {}",
                    i.account, i.url
                ),
            );
            env.hooks.open_url(&i.url, args.no_browser);
        }
        wait(env, "Press Enter once each installation has accepted");
        report = read(client, hook, false).await?;
    }
    if report.in_sync() {
        f.say(
            env.out,
            Level::Success,
            format!("GitHub App {} is in sync", report.slug),
        );
    } else {
        f.say(env.out, Level::Warning, "Still out of sync:");
        for line in report.lines() {
            f.say(env.out, Level::Info, format!("  - {line}"));
        }
        f.say(
            env.out,
            Level::Info,
            "Run axl github app sync again once that is done",
        );
    }
    Ok(AppSyncOutcome { report })
}
