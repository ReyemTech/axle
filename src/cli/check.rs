//! `axl check [--reason <rule-id>="why"]... [--skip <rule-id>]... [--all] [--no-report] [--json]`: runs the
//! repository's guardrail rules (`.axle/rules.toml`, see [`crate::check`]) on the branch's
//! diff, then its acceptance specs (`.axle/specs/`, see [`crate::check::specs`]).
//!
//! Exits 1 when a rule blocks and has no reason, or a spec is `xpass` or `fail`. Everything
//! else exits 0: no rules and no specs, no git, a bad rules or spec file or a fault in `axl`
//! itself print one line on stderr and check nothing of that kind (fail open).
//!
//! The result (the rules', and the specs' from the branch's own spec file) is then posted to
//! the Axle server (`POST /v1/checks`) for the local session or enrolled machine token.
//! The server records it on the session's tasks or the repository's matching PR/task. Recording
//! is fail-open too: no token or server prints one line on stderr and changes nothing else.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use crate::check::{self, report};

#[derive(Debug, Clone, Default, clap::Args)]
pub struct CheckArgs {
    #[command(subcommand)]
    pub command: Option<CheckCommand>,
    /// Override a blocking rule: <rule-id>="why". Repeat for each rule
    #[arg(long = "reason", value_name = "RULE=WHY", value_parser = parse_reason)]
    pub reasons: Vec<(String, String)>,
    /// Do not run this rule; it is reported as skipped. Repeat for each rule
    #[arg(long = "skip", value_name = "RULE")]
    pub skips: Vec<String>,
    /// Run every spec file in .axle/specs, not only the one whose task short id is in the
    /// branch name
    #[arg(long)]
    pub all: bool,
    /// Do not post the result to the Axle server (for CI)
    #[arg(long)]
    pub no_report: bool,
    /// Print the result as JSON instead of the tables and the Markdown blocks
    #[arg(long)]
    pub json: bool,
    /// Record a local PR review result: codex:clean, codex:findings, claude:clean or
    /// claude:findings.
    #[arg(long, value_name = "REVIEWER:OUTCOME", value_parser = parse_review)]
    pub review: Option<Review>,
}

#[derive(Debug, Clone, clap::Subcommand)]
pub enum CheckCommand {
    /// Draft local guardrail rules from GitHub Actions workflows
    Init {
        /// Read workflows and write .axle/rules.toml.draft for review
        #[arg(long, required = true)]
        from_ci: bool,
        /// Write .axle/rules.toml directly, only if it does not exist
        #[arg(long)]
        write: bool,
    },
}

fn init(write: bool) -> ExitCode {
    let result = std::env::current_dir()
        .map_err(|e| format!("no working directory ({e})"))
        .and_then(|cwd| check::git::root(&cwd).map_err(|_| "not in a git repository".into()))
        .and_then(|root| check::init::from_ci(&root, write));
    match result {
        Ok(path) => {
            println!("Wrote {path}. Review the generated rules before running axl check.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("axl check init: {e}");
            ExitCode::FAILURE
        }
    }
}

/// A local PR review result to attach to the check report.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Review {
    /// Reviewer that performed the check.
    pub reviewer: &'static str,
    /// Whether the review found issues.
    pub outcome: &'static str,
}

fn parse_review(s: &str) -> Result<Review, String> {
    let (reviewer, outcome) = s
        .split_once(':')
        .ok_or_else(|| "expected <codex|claude>:<clean|findings>".to_string())?;
    let reviewer = match reviewer {
        "codex" => "codex",
        "claude" => "claude",
        _ => return Err("reviewer must be codex or claude".into()),
    };
    let outcome = match outcome {
        "clean" => "clean",
        "findings" => "findings",
        _ => return Err("outcome must be clean or findings".into()),
    };
    Ok(Review { reviewer, outcome })
}

fn parse_reason(s: &str) -> Result<(String, String), String> {
    let (id, why) = s
        .split_once('=')
        .ok_or_else(|| "expected <rule-id>=\"why\"".to_string())?;
    let (id, why) = (id.trim(), why.trim());
    if id.is_empty() || why.is_empty() {
        return Err("expected <rule-id>=\"why\" with both parts set".into());
    }
    Ok((id.to_string(), why.to_string()))
}

fn fail_open(why: &str) -> ExitCode {
    eprintln!("axl check: {why}; nothing checked");
    ExitCode::SUCCESS
}

pub async fn run(args: CheckArgs) -> ExitCode {
    if let Some(CheckCommand::Init { write, .. }) = args.command {
        return init(write);
    }
    // A fault in axl never blocks the push it guards.
    std::panic::set_hook(Box::new(|_| {
        eprintln!("axl check: internal error; nothing checked");
        std::process::exit(0);
    }));
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => return fail_open(&format!("no working directory ({e})")),
    };
    let Ok(root) = check::git::root(&cwd) else {
        return fail_open("not in a git repository");
    };
    let branch = check::git::branch(&root);
    let specs = match check::specs::select(&root, args.all, branch.as_deref()) {
        Ok(specs) => specs,
        Err(e) => {
            eprintln!("axl check: {e}; specs not run");
            Vec::new()
        }
    };
    let rules = match check::load(&root) {
        Ok(Some(rules)) if !rules.is_empty() => check::git::diff(&root).map(|d| Some((rules, d))),
        Ok(_) => Ok(None),
        Err(e) => Err(e),
    };
    // A rules file that failed to load must not be recorded as "no rules" (that passes).
    let mut rules_failed = false;
    let rules = match rules {
        Ok(rules) => rules,
        Err(e) if specs.is_empty() => return fail_open(&e),
        Err(e) => {
            eprintln!("axl check: {e}; rules not checked");
            rules_failed = true;
            None
        }
    };
    if rules.is_none() && specs.is_empty() && args.review.is_none() {
        return fail_open(&format!("no rules in {}", check::RULES_FILE));
    }
    let reasons: BTreeMap<String, String> = args.reasons.into_iter().collect();
    let skips: HashSet<String> = args.skips.into_iter().collect();
    // Read before anything runs: a rule or spec that writes files must not make the tree it
    // saw dirty.
    let dirty = check::git::dirty(&root);
    let report = match rules {
        Some((rules, diff)) => {
            for id in reasons.keys() {
                if !rules.iter().any(|r| &r.id == id) {
                    eprintln!("axl check: no rule `{id}`; its reason is ignored");
                }
            }
            for id in &skips {
                if !rules.iter().any(|r| &r.id == id) {
                    eprintln!("axl check: --skip {id} matches no rule");
                }
            }
            let questions = asks(&root, &diff, &rules, &skips).await;
            Some(check::check(&root, diff, &rules, &reasons, &skips, questions).await)
        }
        None => None,
    };
    let spec_results = check::specs::check(&root, &specs).await;
    // Write errors (a closed pipe) are ignored: the exit code still tells a failure.
    let text = if args.json {
        let mut json = match report.as_ref().map(serde_json::to_value).transpose() {
            Ok(v) => v.unwrap_or_else(|| serde_json::json!({})),
            Err(e) => return fail_open(&format!("JSON: {e}")),
        };
        if !spec_results.is_empty() {
            json["specs"] = serde_json::json!(spec_results);
        }
        match serde_json::to_string_pretty(&json) {
            Ok(json) => json + "\n",
            Err(e) => return fail_open(&format!("JSON: {e}")),
        }
    } else {
        let mut text = String::new();
        if let Some(report) = &report {
            text = format!("{}\n{}", report::human(report), report::markdown(report));
        }
        if !spec_results.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!(
                "{}\n{}",
                check::specs::human(&spec_results),
                check::specs::markdown(&spec_results)
            ));
        }
        text
    };
    let _ = std::io::stdout().lock().write_all(text.as_bytes());
    // Only the specs of the branch's own task file are the server's business, and only those
    // that could match an approved spec (its name and run limits): one that never could must
    // not get the whole report refused.
    use crate::shared::text::{
        SPEC_MAX_REPORTED as MAX_REPORTED, SPEC_NAME_MAX as NAME_MAX, SPEC_TEXT_MAX as TEXT_MAX,
    };
    let own: Vec<check::specs::SpecResult> = spec_results
        .iter()
        .filter(|r| branch.as_deref().is_some_and(|b| b.contains(&r.file)))
        .filter(|r| {
            !r.name.trim().is_empty()
                && r.name.chars().count() <= NAME_MAX
                && r.file.chars().count() <= NAME_MAX
                && r.run.chars().count() <= TEXT_MAX
        })
        .take(MAX_REPORTED)
        .cloned()
        .collect();
    // With specs but no rules configured, an empty rules report carries them and the head.
    let posted = match &report {
        Some(report) => Some(report.clone()),
        None if !rules_failed && (!own.is_empty() || args.review.is_some()) => {
            check::git::diff(&root).ok().map(|d| check::Report {
                head: d.head,
                base: d.base,
                base_ref: d.base_ref,
                changed_files: Vec::new(),
                rules: Vec::new(),
            })
        }
        None => None,
    };
    if let Some(posted) = &posted
        && !args.no_report
    {
        eprintln!(
            "{}",
            record(&root, posted, &own, dirty, args.review.as_ref()).await
        );
    }
    if report.as_ref().is_some_and(check::Report::blocked) || check::specs::failed(&spec_results) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// What the `ask` rules that apply need: `None` when no such rule applies, so nothing is
/// read and no server is asked.
async fn asks(
    root: &Path,
    diff: &check::git::Diff,
    rules: &[check::Rule],
    skips: &HashSet<String>,
) -> Option<check::Questions> {
    rules
        .iter()
        .any(|r| {
            matches!(r.action, check::Action::Ask(_))
                && !skips.contains(&r.id)
                && r.skip_reason(&diff.changed_files).is_none()
        })
        .then_some(())?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    Some(check::Questions {
        patch: check::git::patch(root, &diff.base),
        reviewer: reviewer().await,
        cache: home.as_deref().and_then(check::ask::cache_dir),
    })
}

/// The reviewer for `ask` rules: `AXL_CHECK_REVIEWER` (`codex`, `claude` or `off`) when set,
/// else the server's `review_local` for this session; `Err` says why there is none.
async fn reviewer() -> Result<check::ask::Reviewer, String> {
    use check::ask::Reviewer;
    if let Ok(v) = std::env::var(check::ask::REVIEWER_ENV) {
        return match v.trim() {
            "codex" => Ok(Reviewer::Codex),
            "claude" => Ok(Reviewer::Claude),
            "off" => Err(format!("{} is off", check::ask::REVIEWER_ENV)),
            other => Err(format!(
                "{} is `{other}`, not codex, claude or off",
                check::ask::REVIEWER_ENV
            )),
        };
    }
    #[derive(serde::Deserialize)]
    struct ReviewLocal {
        allowed: bool,
        #[serde(default)]
        reason: String,
        reviewer: Option<Reviewer>,
    }
    let ask = async {
        let (client, url, token, _) = server()?;
        let res = client
            .get(format!("{url}/v1/review-local"))
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| format!("axle server unreachable: {}", e.without_url()))?;
        if !res.status().is_success() {
            return Err(format!("axle server answered {}", res.status()));
        }
        res.json::<ReviewLocal>()
            .await
            .map_err(|e| format!("bad reply: {}", e.without_url()))
    };
    let r = tokio::time::timeout(RECORD_TIMEOUT, ask)
        .await
        .map_err(|_| "no reviewer: axle server timed out".to_string())?
        .map_err(|e| format!("no reviewer: {e}"))?;
    match (r.allowed, r.reviewer) {
        (true, Some(reviewer)) => Ok(reviewer),
        _ => Err(format!("local review not allowed: {}", r.reason)),
    }
}

/// An HTTP client for this session's server (its headers name the session), the server's
/// URL, the token and the session.
fn server() -> Result<(reqwest::Client, String, String, crate::domain::SessionId), String> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or("no HOME")?;
    let env = crate::bridge::project::Env::from_process();
    let session = crate::hook::guard::find_any_session(&home, &|k| env.get(k).map(str::to_string))
        .ok_or("no Axle session found")?;
    let token = crate::client::read_token_for(
        env.get("AXL_TOKEN"),
        &crate::client::AxlDir::new(&home),
        session.server_name(),
    )?;
    let mut headers = session.client_headers();
    if let Ok(v) = session.session_id.to_string().parse() {
        headers.insert(crate::shared::protocol::SESSION_HEADER, v);
    }
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .timeout(RECORD_TIMEOUT)
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    Ok((
        client,
        session.server_url.trim_end_matches('/').to_string(),
        token,
        session.session_id,
    ))
}

/// The whole exchange with the server gives up after this.
const RECORD_TIMEOUT: Duration = Duration::from_secs(3);

/// Posts `report` to the server and says what became of it, in one line.
async fn record(
    root: &Path,
    report: &check::Report,
    specs: &[check::specs::SpecResult],
    dirty: bool,
    review: Option<&Review>,
) -> String {
    match tokio::time::timeout(RECORD_TIMEOUT, post(root, report, specs, dirty, review)).await {
        Ok(Ok(tasks)) if dirty && !tasks.is_empty() => format!(
            "axl check: recorded on {} with uncommitted changes, so it does not pass this \
             head; commit, then check again",
            tasks.join(", ")
        ),
        Ok(Ok(tasks)) if tasks.is_empty() => {
            "axl check: not recorded: this session holds no task on this branch".into()
        }
        Ok(Ok(tasks)) => format!("axl check: recorded on {}", tasks.join(", ")),
        Ok(Err(why)) => format!("axl check: not recorded ({why})"),
        Err(_) => "axl check: not recorded (axle server timed out)".into(),
    }
}

async fn post(
    root: &Path,
    report: &check::Report,
    specs: &[check::specs::SpecResult],
    dirty: bool,
    review: Option<&Review>,
) -> Result<Vec<String>, String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        tasks: Vec<String>,
    }
    let server = super::check_client::for_repo(root, RECORD_TIMEOUT)?;
    let branch = check::git::branch(root).ok_or("not on a branch")?;
    // The server stores neither the changed files nor rule output: a large diff must not
    // push the body past its size limit.
    let mut slim = report.clone();
    slim.changed_files.clear();
    for r in &mut slim.rules {
        r.output.clear();
        r.note = None;
    }
    let mut body = serde_json::to_value(&slim).map_err(|e| e.to_string())?;
    if let Some(session) = server.session {
        body["session_id"] = serde_json::json!(session);
    }
    body["project_key"] = serde_json::json!(server.project);
    body["folder"] = serde_json::json!(server.folder);
    body["host"] = serde_json::json!(server.host);
    body["branch"] = serde_json::json!(branch);
    // A run on uncommitted changes checked a tree no push carries: it never passes `head`.
    body["dirty"] = serde_json::json!(dirty);
    body["specs"] = serde_json::json!(
        specs
            .iter()
            .map(|spec| crate::shared::checks::Reported {
                file: Some(spec.file.clone()),
                name: spec.name.clone(),
                run: spec.run.clone(),
                expect: spec.expect,
                passed: spec.passed,
                timed_out: spec.timed_out,
                no_tests_matched: spec.no_tests_matched,
                reason: (!spec.output.trim().is_empty()).then(|| spec
                    .output
                    .chars()
                    .take(500)
                    .collect()),
            })
            .collect::<Vec<_>>()
    );
    if let Some(review) = review {
        body["review"] = serde_json::to_value(review).map_err(|e| e.to_string())?;
    }
    let res = server
        .client
        .post(format!("{}/v1/checks", server.url))
        .bearer_auth(server.token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("axle server unreachable: {}", e.without_url()))?;
    if !res.status().is_success() {
        return Err(format!("axle server answered {}", res.status()));
    }
    res.json::<Reply>()
        .await
        .map(|r| r.tasks)
        .map_err(|e| format!("bad reply: {}", e.without_url()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_review_records_and_rejects_unknown_values() {
        assert_eq!(
            parse_review("codex:clean").unwrap(),
            Review {
                reviewer: "codex",
                outcome: "clean"
            }
        );
        assert_eq!(
            parse_review("claude:findings").unwrap(),
            Review {
                reviewer: "claude",
                outcome: "findings"
            }
        );
        assert!(parse_review("other:clean").is_err());
        assert!(parse_review("codex:unknown").is_err());
        assert!(parse_review("codex").is_err());
    }
}
