//! `axl check [--reason <rule-id>="why"]... [--json]`: runs the repository's guardrail rules
//! (`.axle/rules.toml`, see [`crate::check`]) on the branch's diff.
//!
//! Exits 1 when a rule blocks and has no reason. Everything else exits 0: a missing rules
//! file, no git, a bad rules file or a fault in `axl` itself print one line on stderr and
//! check nothing (fail open).
//!
//! The result is then posted to the Axle server (`POST /v1/checks`) for the session that
//! runs it, found like the git guard finds it; the server records it on the tasks that
//! session holds on the branch. Recording is fail-open too: no session, no token or no
//! server prints one line on stderr and changes nothing else.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use crate::check::{self, report};

#[derive(Debug, Clone, Default, clap::Args)]
pub struct CheckArgs {
    /// Override a blocking rule: <rule-id>="why". Repeat for each rule
    #[arg(long = "reason", value_name = "RULE=WHY", value_parser = parse_reason)]
    pub reasons: Vec<(String, String)>,
    /// Print the result as JSON instead of the table and the Guardrails block
    #[arg(long)]
    pub json: bool,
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
    let rules = match check::load(&root) {
        Ok(Some(rules)) if !rules.is_empty() => rules,
        Ok(_) => return fail_open(&format!("no rules in {}", check::RULES_FILE)),
        Err(e) => return fail_open(&e),
    };
    let diff = match check::git::diff(&root) {
        Ok(d) => d,
        Err(e) => return fail_open(&e),
    };
    let reasons: BTreeMap<String, String> = args.reasons.into_iter().collect();
    for id in reasons.keys() {
        if !rules.iter().any(|r| &r.id == id) {
            eprintln!("axl check: no rule `{id}`; its reason is ignored");
        }
    }
    // Read before the rules run: a rule that writes files must not make the tree it saw dirty.
    let dirty = check::git::dirty(&root);
    let report = check::check(&root, diff, &rules, &reasons).await;
    // Write errors (a closed pipe) are ignored: the exit code still tells a block.
    let text = if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => json + "\n",
            Err(e) => return fail_open(&format!("JSON: {e}")),
        }
    } else {
        format!("{}\n{}", report::human(&report), report::markdown(&report))
    };
    let _ = std::io::stdout().lock().write_all(text.as_bytes());
    eprintln!("{}", record(&root, &report, dirty).await);
    if report.blocked() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The whole exchange with the server gives up after this.
const RECORD_TIMEOUT: Duration = Duration::from_secs(3);

/// Posts `report` to the server and says what became of it, in one line.
async fn record(root: &Path, report: &check::Report, dirty: bool) -> String {
    match tokio::time::timeout(RECORD_TIMEOUT, post(root, report, dirty)).await {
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

async fn post(root: &Path, report: &check::Report, dirty: bool) -> Result<Vec<String>, String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        tasks: Vec<String>,
    }
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or("no HOME")?;
    let session = crate::hook::guard::find_any_session(&home).ok_or("no Axle session found")?;
    let env = crate::bridge::project::Env::from_process();
    let token = crate::client::read_token_for(
        env.get("AXL_TOKEN"),
        &crate::client::AxlDir::new(&home),
        session.server_name(),
    )?;
    let branch = check::git::branch(root).ok_or("not on a branch")?;
    // The server stores neither the changed files nor rule output: a large diff must not
    // push the body past its size limit.
    let mut slim = report.clone();
    slim.changed_files.clear();
    for r in &mut slim.rules {
        r.output.clear();
    }
    let mut body = serde_json::to_value(&slim).map_err(|e| e.to_string())?;
    body["session_id"] = serde_json::json!(session.session_id);
    body["branch"] = serde_json::json!(branch);
    // A run on uncommitted changes checked a tree no push carries: it never passes `head`.
    body["dirty"] = serde_json::json!(dirty);
    let client = reqwest::Client::builder()
        .default_headers(session.client_headers())
        .timeout(RECORD_TIMEOUT)
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let res = client
        .post(format!(
            "{}/v1/checks",
            session.server_url.trim_end_matches('/')
        ))
        .bearer_auth(token)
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
