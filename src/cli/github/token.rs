//! `axl github token [--merge]`: open GitHub's fine-grained token form pre-filled with what
//! Axle needs, read the token without echoing it (or from stdin), have the server check it
//! against every project repository and store it sealed, or print it (`--print`).

use serde_json::json;

use super::{GithubEnv, OwnerClient, decode, notes, usage};
use crate::cli::flow::Level;
use crate::client::ClientError;
use crate::delivery::github::permissions::{MERGE_PERMISSIONS, READ_PERMISSIONS, WORKFLOWS};
use crate::delivery::github::verify::RepoCheck;
use crate::service::forge_credentials::TokenCheck;
use crate::service::forge_status::{CredentialView, GithubInfo};

/// How long the pre-filled token lives, in days.
const EXPIRES_IN_DAYS: &str = "90";

pub struct TokenArgs {
    /// The write token (`AXL_GITHUB_MERGE_TOKEN`'s role), not the read token.
    pub merge: bool,
    /// Add Workflows: write (merge token only).
    pub workflows: bool,
    /// The organization that owns the repositories (the form's resource owner).
    pub org: Option<String>,
    /// Read the token from stdin instead of a hidden prompt.
    pub token_stdin: bool,
    /// Check the token and print it as an env line instead of storing it.
    pub print: bool,
    pub no_browser: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenOutcome {
    pub stored: bool,
    /// The server uses the token only after a restart.
    pub restart: bool,
    pub repos: Vec<RepoCheck>,
}

/// GitHub's new fine-grained token form, pre-filled: name, description, 90 days, the
/// resource owner with `org`, and one `<permission>=<read|write>` per permission Axle needs
/// (`docs/delivery.md`, "The token" and "The merge token").
pub fn token_template_url(
    web_url: &str,
    merge: bool,
    workflows: bool,
    org: Option<&str>,
) -> String {
    let (name, description) = if merge {
        (
            "Axle merge",
            "Axle merges pull requests, posts review requests and retargets stacked PRs",
        )
    } else {
        (
            "Axle read",
            "Axle reads pull requests, checks, statuses, rulesets, releases and deployments",
        )
    };
    let mut params: Vec<(&str, &str)> = vec![
        ("name", name),
        ("description", description),
        ("expires_in", EXPIRES_IN_DAYS),
    ];
    if let Some(org) = org.map(str::trim).filter(|o| !o.is_empty()) {
        params.push(("target_name", org));
    }
    let perms = if merge {
        MERGE_PERMISSIONS
    } else {
        READ_PERMISSIONS
    };
    params.extend(perms.iter().copied());
    if merge && workflows {
        params.push(WORKFLOWS);
    }
    let base = format!(
        "{}/settings/personal-access-tokens/new",
        web_url.trim_end_matches('/')
    );
    match reqwest::Url::parse_with_params(&base, &params) {
        Ok(u) => u.to_string(),
        Err(_) => base,
    }
}

fn check_line(c: &RepoCheck) -> (Level, String) {
    if !c.visible {
        return (
            Level::Warning,
            format!(
                "{}: {}",
                c.repo,
                c.error.as_deref().unwrap_or("not visible to this token")
            ),
        );
    }
    let mut parts = Vec::new();
    if !c.missing.is_empty() {
        parts.push(format!("lacks {}", c.missing.join(", ")));
    }
    if let Some(e) = &c.error {
        parts.push(format!("check incomplete ({e})"));
    }
    // A read probe's 404 on a visible repository: the token likely lacks that permission.
    let reads: Vec<&String> = c
        .unverified
        .iter()
        .filter(|u| u.ends_with(": read"))
        .collect();
    if !reads.is_empty() {
        parts.push(format!(
            "{} likely missing (GitHub answered 404)",
            reads
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let c = &RepoCheck {
        unverified: c
            .unverified
            .iter()
            .filter(|u| !u.ends_with(": read"))
            .cloned()
            .collect(),
        ..c.clone()
    };
    if !c.unverified.is_empty() && parts.is_empty() {
        return (
            Level::Info,
            format!(
                "{}: reads work; {} not confirmed (GitHub shows it at the first write)",
                c.repo,
                c.unverified.join(", ")
            ),
        );
    }
    if !c.unverified.is_empty() {
        parts.push(format!("{} not confirmed", c.unverified.join(", ")));
    }
    if parts.is_empty() {
        (
            Level::Success,
            format!("{}: every permission Axle needs", c.repo),
        )
    } else {
        (Level::Warning, format!("{}: {}", c.repo, parts.join("; ")))
    }
}

pub async fn token(env: &mut GithubEnv<'_>, args: TokenArgs) -> Result<TokenOutcome, ClientError> {
    if !args.token_stdin && !env.hooks.terminal() {
        return Err(usage(
            "no terminal to read the token from: pass --token-stdin and pipe the token in",
        ));
    }
    if args.workflows && !args.merge {
        return Err(usage("--workflows is for the merge token: add --merge"));
    }
    let f = crate::cli::flow::current();
    let client = OwnerClient::connect(env, args.no_browser).await?;
    let info: GithubInfo = decode("/v1/admin/github", client.get("/v1/admin/github").await?)?;
    if !args.print && !info.secret_key {
        return Err(usage(
            "the server has no AXL_SECRET_KEY, so it cannot store a token: set it and restart \
             the server, or use --print to put the token in your own secret store",
        ));
    }
    let which = if args.merge { "merge" } else { "read" };
    if !args.token_stdin {
        let url = token_template_url(
            &info.web_url,
            args.merge,
            args.workflows,
            args.org.as_deref(),
        );
        f.say(
            notes(&mut *env.out, &mut *env.err, args.print),
            Level::Step,
            format!("Create the {which} token on GitHub (choose the repositories of your projects, then Generate): {url}"),
        );
        env.hooks.open_url(&url, args.no_browser);
    }
    let raw = if args.token_stdin {
        env.hooks.read_stdin()?
    } else {
        env.hooks
            .read_secret(&format!("Paste the {which} token (hidden)"))?
    };
    let token = raw.trim().to_string();
    if token.is_empty() {
        return Err(usage("no token given"));
    }
    if token.chars().any(char::is_whitespace) {
        return Err(usage("a GitHub token has no spaces or line breaks"));
    }
    let spinner = f.spinner("Checking the token on each project repository");
    let answer = client
        .post_waiting(
            "/v1/admin/github/tokens",
            &json!({ "purpose": which, "token": token, "dry_run": args.print }),
            token_check_wait(info.check_repos),
        )
        .await;
    let answer = match answer {
        Ok(a) => {
            spinner.stop("Token checked");
            a
        }
        Err(e) => {
            spinner.error("The token was not accepted");
            return Err(e);
        }
    };
    let check: TokenCheck = decode("/v1/admin/github/tokens", answer["check"].clone())?;
    let stored: Option<CredentialView> = serde_json::from_value(answer["credential"].clone()).ok();
    let restart = answer["restart"].as_bool().unwrap_or(false);
    f.say(
        notes(&mut *env.out, &mut *env.err, args.print),
        Level::Info,
        format!("The token belongs to {}", check.login),
    );
    if check.repos.is_empty() {
        f.say(
            notes(&mut *env.out, &mut *env.err, args.print),
            Level::Warning,
            "No project names a GitHub repository yet, so no repository was checked",
        );
    }
    for c in &check.repos {
        let (level, line) = check_line(c);
        f.say(notes(&mut *env.out, &mut *env.err, args.print), level, line);
    }
    if args.print {
        let var = if args.merge {
            "AXL_GITHUB_MERGE_TOKEN"
        } else {
            "AXL_GITHUB_TOKEN"
        };
        // The one place a secret is written: stdout, because the owner asked for it.
        let _ = writeln!(env.out, "{var}={token}");
    } else if let Some(c) = &stored {
        f.say(
            env.out,
            Level::Success,
            format!(
                "Stored the {which} token …{}; status: axl github status",
                c.last4.clone().unwrap_or_default()
            ),
        );
        if restart {
            f.say(
                env.out,
                Level::Warning,
                "The server started without this kind of GitHub credential: restart it to start using the token",
            );
        }
    }
    Ok(TokenOutcome {
        stored: stored.is_some(),
        restart,
        repos: check.repos,
    })
}

/// How long `axl github token` waits for the server's check: the server reads
/// `CHECK_CONCURRENCY` repositories at a time, each with up to six sequential requests of up
/// to `REQUEST_TIMEOUT`, plus a minute of margin; at least the client's usual minute, at most
/// half an hour.
pub(crate) fn token_check_wait(repos: usize) -> std::time::Duration {
    use crate::delivery::github::client::REQUEST_TIMEOUT;
    use crate::service::forge_credentials::CHECK_CONCURRENCY;
    const PROBES_PER_REPO: u32 = 6;
    const MARGIN: std::time::Duration = std::time::Duration::from_secs(60);
    const CAP: std::time::Duration = std::time::Duration::from_secs(30 * 60);
    let batches = u32::try_from(repos.div_ceil(CHECK_CONCURRENCY)).unwrap_or(u32::MAX);
    REQUEST_TIMEOUT
        .saturating_mul(PROBES_PER_REPO.saturating_mul(batches))
        .saturating_add(MARGIN)
        .clamp(std::time::Duration::from_secs(60), CAP)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::token_check_wait;

    #[test]
    fn token_check_wait_grows_with_the_repos() {
        // No repos, or one batch: the usual minute is enough (2 min 60 s at worst).
        assert_eq!(token_check_wait(0), Duration::from_secs(60));
        assert_eq!(token_check_wait(4), Duration::from_secs(6 * 20 + 60));
        // Nine slow repos are three batches of four: 3 × 6 × 20 s, plus the margin, which
        // the old fixed minute cut short.
        assert_eq!(token_check_wait(9), Duration::from_secs(3 * 6 * 20 + 60));
        // Bounded.
        assert_eq!(token_check_wait(10_000), Duration::from_secs(30 * 60));
    }
}
