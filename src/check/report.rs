//! `axl check`'s output: a plain table for the terminal and a "Guardrails" markdown block
//! for the pull request body.

use super::{Report, RuleResult, Status};

/// The output lines shown under a rule that did not pass.
const OUTPUT_LINES: usize = 20;

fn result_word(r: &RuleResult) -> &'static str {
    match r.status {
        Status::Pass => "pass",
        Status::Block => "BLOCK",
        Status::Override => "overridden",
        Status::Skip => "skipped",
    }
}

fn note(r: &RuleResult) -> String {
    match r.status {
        Status::Pass => r.note.clone().unwrap_or_default(),
        Status::Skip => r
            .note
            .clone()
            .unwrap_or_else(|| "no changed file matches its paths".into()),
        Status::Block | Status::Override => {
            let why = if let Some(note) = &r.note {
                note.clone()
            } else if r.timed_out {
                "timed out".to_string()
            } else {
                match r.exit_code {
                    Some(c) => format!("exit {c}"),
                    None => "killed".into(),
                }
            };
            match &r.reason {
                Some(reason) => format!("{why}; reason: {reason}"),
                None => why,
            }
        }
    }
}

fn duration(r: &RuleResult) -> String {
    if r.status == Status::Skip && r.duration_ms == 0 {
        "-".into()
    } else {
        format!("{:.1}s", r.duration_ms as f64 / 1000.0)
    }
}

/// The terminal table, then the end of each failed rule's output, then a summary line.
pub fn human(report: &Report) -> String {
    let id_w = report
        .rules
        .iter()
        .map(|r| r.id.chars().count())
        .chain([4])
        .max()
        .unwrap_or(4);
    let mut out = format!(
        "{} changed file(s) since {} ({})\n\n",
        report.changed_files.len(),
        report.base_ref,
        short(&report.base)
    );
    out.push_str(&format!(
        "{:id_w$}  {:10}  {:>6}  NOTE\n",
        "RULE", "RESULT", "TIME"
    ));
    for r in &report.rules {
        out.push_str(
            format!(
                "{:id_w$}  {:10}  {:>6}  {}",
                r.id,
                result_word(r),
                duration(r),
                note(r)
            )
            .trim_end(),
        );
        out.push('\n');
    }
    for r in report.rules.iter().filter(|r| !r.output.is_empty()) {
        out.push_str(&format!("\n--- {} ({}) ---\n", r.id, result_word(r)));
        let lines: Vec<&str> = r.output.lines().collect();
        for line in &lines[lines.len().saturating_sub(OUTPUT_LINES)..] {
            out.push_str(line);
            out.push('\n');
        }
    }
    let blocking = report
        .rules
        .iter()
        .filter(|r| r.status == Status::Block)
        .count();
    out.push('\n');
    if blocking == 0 {
        out.push_str("Guardrails: no rule blocks.\n");
    } else {
        out.push_str(&format!(
            "Guardrails: {blocking} rule(s) block. Fix them, or override one with \
             --reason <rule-id>=\"why\".\n"
        ));
    }
    out
}

/// The "Guardrails" block for a pull request body.
pub fn markdown(report: &Report) -> String {
    let mut out = format!(
        "### Guardrails\n\n`axl check` on `{}` against `{}` (`{}`):\n\n| Rule | Result | Note |\n|---|---|---|\n",
        short(&report.head),
        report.base_ref,
        short(&report.base)
    );
    for r in &report.rules {
        out.push_str(&format!(
            "| `{}` | {} | {} |\n",
            r.id,
            result_word(r),
            cell(&note(r))
        ));
    }
    out
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// A table cell: one line, with `|` escaped.
pub(super) fn cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str, status: Status, reason: Option<&str>) -> RuleResult {
        RuleResult {
            id: id.into(),
            status,
            exit_code: (status != Status::Skip && status != Status::Pass).then_some(1),
            timed_out: false,
            duration_ms: 1200,
            reason: reason.map(str::to_string),
            output: String::new(),
            note: None,
        }
    }

    #[test]
    fn markdown_escapes_reasons() {
        let report = Report {
            head: "a".repeat(40),
            base: "b".repeat(40),
            base_ref: "origin/main".into(),
            changed_files: vec![],
            rules: vec![
                rule("ok", Status::Pass, None),
                rule(
                    "docs",
                    Status::Override,
                    Some("no user-visible | change\nhere"),
                ),
            ],
        };
        let md = markdown(&report);
        assert!(md.contains("| `ok` | pass |  |"), "{md}");
        assert!(
            md.contains(
                "| `docs` | overridden | exit 1; reason: no user-visible \\| change here |"
            ),
            "{md}"
        );
        assert!(human(&report).contains("no rule blocks"));
    }
}
