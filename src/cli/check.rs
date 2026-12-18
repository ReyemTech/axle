//! `axl check [--reason <rule-id>="why"]... [--json]`: runs the repository's guardrail rules
//! (`.axle/rules.toml`, see [`crate::check`]) on the branch's diff.
//!
//! Exits 1 when a rule blocks and has no reason. Everything else exits 0: a missing rules
//! file, no git, a bad rules file or a fault in `axl` itself print one line on stderr and
//! check nothing (fail open).

use std::collections::BTreeMap;
use std::io::Write;
use std::process::ExitCode;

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
    if report.blocked() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
