//! `axl github status [--json]` and `axl github revoke <id>`.

use std::fmt::Write as _;

use time::OffsetDateTime;
use time::macros::format_description;
use uuid::Uuid;

use super::{GithubEnv, OwnerClient, decode};
use crate::cli::flow::Level;
use crate::cli::ui::{self, Kind};
use crate::client::ClientError;
use crate::shared::forge::{GithubStatus, LaneStatus, RepoStatus};

pub struct StatusArgs {
    /// Print the server's JSON instead of the table.
    pub json: bool,
    pub no_browser: bool,
    /// Draw tables (stdout is a terminal); the plain lines otherwise.
    pub table: bool,
    pub color: bool,
}

/// Reads `GET /v1/admin/github/status` and prints it.
pub async fn status(
    env: &mut GithubEnv<'_>,
    args: StatusArgs,
) -> Result<GithubStatus, ClientError> {
    let client = OwnerClient::connect(env, args.no_browser).await?;
    let spinner = crate::cli::flow::current().spinner("Reading GitHub status");
    let raw = client.get("/v1/admin/github/status").await;
    let raw = match raw {
        Ok(v) => {
            spinner.stop("GitHub status read");
            v
        }
        Err(e) => {
            spinner.error("Could not read the GitHub status");
            return Err(e);
        }
    };
    let status: GithubStatus = decode("/v1/admin/github/status", raw.clone())?;
    if args.json {
        let _ = writeln!(
            env.out,
            "{}",
            serde_json::to_string_pretty(&raw).unwrap_or_default()
        );
    } else {
        let _ = write!(
            env.out,
            "{}",
            render_status(&status, args.color, args.table)
        );
    }
    Ok(status)
}

/// `axl github revoke <id>`.
pub async fn revoke(
    env: &mut GithubEnv<'_>,
    id: Uuid,
    no_browser: bool,
) -> Result<(), ClientError> {
    let client = OwnerClient::connect(env, no_browser).await?;
    client
        .delete(&format!("/v1/admin/github/credentials/{id}"))
        .await?;
    crate::cli::flow::current().say(env.out, Level::Success, format!("Revoked credential {id}"));
    Ok(())
}

fn when(t: OffsetDateTime) -> String {
    t.format(format_description!(
        "[year]-[month]-[day] [hour]:[minute] UTC"
    ))
    .unwrap_or_default()
}

fn lane_text(l: &LaneStatus) -> String {
    match (&l.source, &l.error) {
        (Some(src), _) => src.clone(),
        (None, Some(_)) => "error".to_string(),
        (None, None) => "none".to_string(),
    }
}

fn missing_text(l: &LaneStatus) -> String {
    match (&l.source, &l.missing) {
        (None, _) => "-".to_string(),
        (Some(_), None) => "unknown".to_string(),
        (Some(_), Some(m)) if m.is_empty() && l.unverified.is_empty() => "none".to_string(),
        (Some(_), Some(m)) => {
            let mut parts = m.clone();
            parts.extend(l.unverified.iter().map(|u| format!("{u} (not confirmed)")));
            parts.join(", ")
        }
    }
}

fn rate_text(r: &RepoStatus) -> String {
    match (&r.rate_limit, &r.rate_limit_error) {
        (Some(rl), _) => format!(
            "{} of {} left, resets {}",
            rl.remaining,
            rl.limit,
            rl.reset_at
                .format(format_description!("[hour]:[minute] UTC"))
                .unwrap_or_default()
        ),
        (None, Some(e)) => format!("unknown ({e})"),
        (None, None) => "-".to_string(),
    }
}

fn webhook_text(r: &RepoStatus) -> String {
    match &r.webhook {
        None => "not set up".to_string(),
        Some(v) => v
            .get("summary")
            .and_then(|s| s.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| v.to_string()),
    }
}

/// The status as text: the server's setup, a row per repo (a table when `table`, else
/// labelled lines), the problems under it, then credentials and installations. Colour only
/// decorates words that read the same without it.
pub fn render_status(s: &GithubStatus, color: bool, table: bool) -> String {
    let mut out = String::new();
    let i = &s.info;
    let _ = writeln!(out, "{}", ui::heading("GitHub", color));
    let _ = writeln!(out, "  Host:        {} (API {})", i.host, i.api_url);
    let app = match (&i.app, &i.app_error) {
        (Some(a), _) => ui::state(&format!("{} ({})", a.app_id, a.from), Kind::Ok, color),
        (None, Some(e)) => ui::state(e, Kind::Err, color),
        (None, None) => ui::state("none", Kind::Info, color),
    };
    let _ = writeln!(out, "  App:         {app}");
    let key = if i.secret_key {
        ui::state("set", Kind::Ok, color)
    } else {
        ui::state("not set (storing is refused)", Kind::Warn, color)
    };
    let _ = writeln!(out, "  Secret key:  {key}");
    if !i.source_on {
        let _ = writeln!(
            out,
            "  Source:      {}",
            ui::state(
                "off until the server restarts with a credential",
                Kind::Warn,
                color
            )
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", ui::heading("Repositories", color));
    if s.repos.is_empty() {
        let _ = writeln!(out, "  No project names a GitHub repository yet.");
    } else if table {
        let mut t = ui::table(&[
            "Repo",
            "Read",
            "Write",
            "Read lacks",
            "Write lacks",
            "Rate limit",
            "Webhook",
            "Last observed",
        ]);
        for r in &s.repos {
            t.add_row(vec![
                r.repo.clone(),
                lane_text(&r.read),
                lane_text(&r.write),
                missing_text(&r.read),
                missing_text(&r.write),
                rate_text(r),
                webhook_text(r),
                r.last_observed_at
                    .map(when)
                    .unwrap_or_else(|| "never".into()),
            ]);
        }
        let _ = writeln!(out, "{t}");
    } else {
        for r in &s.repos {
            let _ = writeln!(out, "  {}", r.repo);
            let lane = |l: &LaneStatus| match &l.credential {
                Some(c) => format!("{c} [{}]", l.source.clone().unwrap_or_default()),
                None => lane_text(l),
            };
            let _ = writeln!(out, "    Read:          {}", lane(&r.read));
            let _ = writeln!(out, "    Write:         {}", lane(&r.write));
            let _ = writeln!(out, "    Read lacks:    {}", missing_text(&r.read));
            let _ = writeln!(out, "    Write lacks:   {}", missing_text(&r.write));
            let _ = writeln!(out, "    Rate limit:    {}", rate_text(r));
            let _ = writeln!(out, "    Webhook:       {}", webhook_text(r));
            let _ = writeln!(
                out,
                "    Last observed: {}",
                r.last_observed_at
                    .map(when)
                    .unwrap_or_else(|| "never".into())
            );
        }
    }
    let problems: Vec<String> = s
        .repos
        .iter()
        .flat_map(|r| {
            [("read", &r.read), ("write", &r.write)]
                .into_iter()
                .flat_map(move |(what, l)| {
                    // The error, then where to fix what the lane lacks.
                    [
                        l.error
                            .as_ref()
                            .map(|e| format!("{} ({what}): {e}", r.repo)),
                        l.fix
                            .as_ref()
                            .map(|f| format!("{} ({what}) fix: {f}", r.repo)),
                    ]
                    .into_iter()
                    .flatten()
                })
        })
        .collect();
    if !problems.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", ui::heading("Problems", color));
        for p in problems {
            let _ = writeln!(out, "  {}", ui::state(&p, Kind::Warn, color));
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", ui::heading("Stored credentials", color));
    if s.credentials.is_empty() {
        let _ = writeln!(out, "  none");
    }
    for c in &s.credentials {
        let what = match c.kind.as_str() {
            "app" => format!("App {}", c.account.clone().unwrap_or_default()),
            _ => format!(
                "{} token …{} ({})",
                c.purpose,
                c.last4.clone().unwrap_or_default(),
                c.account.clone().unwrap_or_default()
            ),
        };
        let kind = if c.status == "active" {
            Kind::Ok
        } else {
            Kind::Err
        };
        let reason = c
            .status_reason
            .as_ref()
            .map(|r| format!(": {r}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  {}  {what}  {}",
            c.id,
            ui::state(&format!("{}{reason}", c.status), kind, color)
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", ui::heading("App installations", color));
    if s.installations.is_empty() {
        let _ = writeln!(out, "  none");
    }
    for inst in &s.installations {
        let repos = if inst.selection == "all" {
            "all of its repositories".to_string()
        } else {
            inst.repositories.join(", ")
        };
        let _ = writeln!(
            out,
            "  {} on {} ({}, bound {}): {repos}",
            inst.id, inst.account, inst.status, inst.binding
        );
    }
    out
}
