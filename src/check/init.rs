//! Draft local checks from the data in GitHub Actions workflows.

mod command;
mod files;
mod yaml;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::os::fd::OwnedFd;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

const WORKFLOWS: &str = ".github/workflows";
const DRAFT_FILE: &str = ".axle/rules.toml.draft";
const MAX_DRAFT: usize = 4 * 1024 * 1024;

/// Reads workflows without executing any of their steps and exclusively creates a rules
/// file. Returns its repository-relative path.
pub fn from_ci(root: &Path, write: bool) -> Result<&'static str, String> {
    let root = files::repo(root).map_err(|e| format!("open repository: {e}"))?;
    let workflows = files::directory(&root, ".github")
        .and_then(|github| files::directory(&github, "workflows"))
        .map_err(|e| format!("{WORKFLOWS}: {e}"))?;
    let names = files::workflows(&workflows).map_err(|e| format!("{WORKFLOWS}: {e}"))?;
    if names.is_empty() {
        return Err(format!("no .yml or .yaml workflows in {WORKFLOWS}"));
    }

    let local = files::directory(&root, ".axle")
        .ok()
        .and_then(|dir| files::read(&dir, c"rules.toml").ok())
        .and_then(|text| super::parse(&text).ok())
        .unwrap_or_default();
    let mut draft = String::from(
        "# Drafted by axl check init --from-ci. Review each rule and script before use.\n\
         # Skipped entries identify the workflow, job and step for manual review.\n",
    );
    for (index, name) in names.iter().enumerate() {
        let filename = name
            .to_str()
            .map_err(|_| format!("invalid workflow name {name:?}"))?;
        let source = format!("{WORKFLOWS}/{filename}");
        let workflow = files::read(&workflows, name)
            .map_err(|e| format!("{source:?}: {e}"))
            .and_then(|text| yaml::parse(&text).map_err(|e| format!("{source:?}: {e}")))?;
        render(&root, &source, index + 1, &workflow, &local, &mut draft)?;
    }
    super::parse(&draft).map_err(|e| format!("generated rules are invalid: {e}"))?;

    let (path, name) = if write {
        (super::RULES_FILE, "rules.toml")
    } else {
        (DRAFT_FILE, "rules.toml.draft")
    };
    files::output(&root, name, &draft).map_err(|e| format!("{path}: {e}"))?;
    Ok(path)
}

#[derive(Serialize)]
struct DraftRule<'a> {
    id: String,
    run: String,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    paths: &'a [String],
    timeout: u64,
}

fn render(
    root: &OwnedFd,
    source: &str,
    workflow_index: usize,
    workflow: &Value,
    local: &[super::Rule],
    draft: &mut String,
) -> Result<(), String> {
    let jobs = workflow["jobs"]
        .as_object()
        .ok_or_else(|| format!("{source:?}: expected a YAML jobs mapping"))?;
    let paths = workflow_paths(&workflow["on"]);
    let inherited_credentials =
        credentials(&workflow["env"]) || credentials(&workflow["permissions"]);
    for (job_index, (job_name, job)) in jobs.iter().enumerate() {
        let location = format!("{source} / {}", bounded_label(job_name));
        let job_skip = job_skip(job, inherited_credentials);
        let Some(steps) = job["steps"].as_array() else {
            note(draft, &location, job_skip.unwrap_or("job has no steps"))?;
            continue;
        };
        for (step_index, step) in steps.iter().enumerate() {
            let step_number = step_index + 1;
            let location = format!("{location} / step {step_number}");
            let candidate = paths.as_ref().map_err(|reason| *reason).and_then(|paths| {
                if let Some(reason) = job_skip {
                    return Err(reason);
                }
                let (run, timeout) = step_rule(root, workflow, job, step, local)?;
                Ok(DraftRule {
                    id: format!("ci-{workflow_index}-{}-{step_number}", job_index + 1),
                    run,
                    paths,
                    timeout,
                })
            });
            match candidate {
                Ok(rule) => {
                    writeln!(draft, "\n# {}", location.escape_debug()).unwrap();
                    draft.push_str(
                        &toml::to_string(&std::collections::BTreeMap::from([("rule", [rule])]))
                            .map_err(|e| format!("serialize generated rule: {e}"))?,
                    );
                    limit_draft(draft)?;
                }
                Err(reason) => note(draft, &location, reason)?,
            }
        }
    }
    Ok(())
}

fn bounded_label(label: &str) -> String {
    label.chars().take(96).collect()
}

fn note(draft: &mut String, source: &str, reason: &str) -> Result<(), String> {
    writeln!(draft, "# Skipped {}: {reason}", source.escape_debug()).unwrap();
    limit_draft(draft)
}

fn limit_draft(draft: &str) -> Result<(), String> {
    if draft.len() > MAX_DRAFT {
        return Err("generated draft exceeds the size limit".into());
    }
    Ok(())
}

/// Unfiltered push or pull-request events make the union unfiltered. Negated/ignored
/// filters affect that union in ways a single list of positive Axle globs cannot express.
fn workflow_paths(on: &Value) -> Result<Vec<String>, &'static str> {
    let Some(events) = on.as_object() else {
        if on.is_string() || on.is_array() || on.is_null() {
            return Ok(Vec::new());
        }
        return Err("unsupported workflow events");
    };
    let mut paths = BTreeSet::new();
    let mut unfiltered = false;
    for event in ["push", "pull_request"] {
        let Some(filter) = events.get(event) else {
            continue;
        };
        if filter.get("paths-ignore").is_some() {
            return Err("unsupported paths-ignore filter");
        }
        let Some(value) = filter.get("paths") else {
            unfiltered = true;
            continue;
        };
        let values = value
            .as_array()
            .filter(|values| !values.is_empty())
            .ok_or("expected a nonempty paths filter list")?;
        for value in values {
            let path = value.as_str().ok_or("expected a string path filter")?;
            if path.starts_with('!') {
                return Err("unsupported negated path filter");
            }
            if path.is_empty()
                || path.len() > 256
                || path.contains(['?', '+', '{', '}', '\\'])
                || path.chars().any(char::is_control)
                || globset::Glob::new(path).is_err()
            {
                return Err("unsupported GitHub path glob");
            }
            paths.insert(path.to_owned());
            if paths.len() > 128 {
                return Err("too many workflow path filters");
            }
        }
    }
    if unfiltered {
        paths.clear();
    }
    Ok(paths.into_iter().collect())
}

fn job_skip(job: &Value, inherited_credentials: bool) -> Option<&'static str> {
    if !job["services"].is_null() || !job["container"].is_null() {
        Some("job needs services or a container")
    } else if !job["strategy"]["matrix"].is_null() {
        Some("matrix job")
    } else if !job["environment"].is_null() {
        Some("deployment environment")
    } else if !job["uses"].is_null() {
        Some("reusable workflow action")
    } else if permits_failure(job) {
        Some("job uses continue-on-error")
    } else if inherited_credentials
        || ["env", "if", "permissions"]
            .iter()
            .any(|field| credentials(&job[*field]))
    {
        Some("job needs credentials")
    } else {
        None
    }
}

// A dynamic value might allow failures. Import only the default or an explicit false.
fn permits_failure(scope: &Value) -> bool {
    let setting = &scope["continue-on-error"];
    !setting.is_null()
        && !setting
            .as_str()
            .is_some_and(|literal| literal.eq_ignore_ascii_case("false"))
}

fn credential_text(s: &str) -> bool {
    if !s.contains("${{") {
        return false;
    }
    let compact = s
        .to_ascii_lowercase()
        .replace(|c: char| c.is_ascii_whitespace(), "");
    s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| word.eq_ignore_ascii_case("secrets"))
        || ["github.token", "github['token']", "github[\"token\"]"]
            .iter()
            .any(|pattern| compact.contains(pattern))
}

fn credentials(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            let key = key.to_ascii_uppercase();
            (key == "ID-TOKEN" && value.as_str() == Some("write"))
                || [
                    "_TOKEN",
                    "_PASSWORD",
                    "_SECRET",
                    "_CREDENTIALS",
                    "_PRIVATE_KEY",
                    "_ACCESS_KEY",
                    "_ACCESS_KEY_ID",
                    "_API_KEY",
                    "_DEPLOY_KEY",
                    "_SECRET_KEY",
                ]
                .iter()
                .any(|suffix| key.ends_with(suffix))
                || credentials(value)
        }),
        Value::Array(items) => items.iter().any(credentials),
        Value::String(s) => credential_text(s),
        _ => false,
    }
}

fn configured<'a>(
    workflow: &'a Value,
    job: &'a Value,
    step: &'a Value,
    key: &str,
) -> Option<&'a Value> {
    step.get(key)
        .or_else(|| job["defaults"]["run"].get(key))
        .or_else(|| workflow["defaults"]["run"].get(key))
}

fn step_rule(
    root: &OwnedFd,
    workflow: &Value,
    job: &Value,
    step: &Value,
    local: &[super::Rule],
) -> Result<(String, u64), &'static str> {
    if let Some(uses) = step["uses"].as_str() {
        return Err(if uses.to_ascii_lowercase().contains("cache") {
            "cache action"
        } else {
            "setup action or other uses step"
        });
    }
    if permits_failure(step) {
        return Err("step uses continue-on-error");
    }
    if credentials(step) {
        return Err("step needs credentials");
    }
    let run = step["run"].as_str().ok_or("step has no run command")?;
    if run.contains("${{") {
        return Err("GitHub Actions expression");
    }
    if configured(workflow, job, step, "shell")
        .is_some_and(|shell| !matches!(shell.as_str(), Some("sh" | "bash")))
    {
        return Err("unsupported workflow shell");
    }
    let path = configured(workflow, job, step, "working-directory")
        .map(|value| {
            value
                .as_str()
                .filter(|path| {
                    !path.is_empty()
                        && !path.starts_with(['/', '-'])
                        && path
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"/_-.".contains(&c))
                })
                .ok_or("unsupported working directory")
        })
        .transpose()?
        .unwrap_or(".");
    let dir = files::relative_dir(root, Path::new(path))
        .map_err(|_| "unsafe or missing working directory")?;
    let path = path.trim_start_matches("./");
    let in_dir = |command: &str| {
        if matches!(path, "" | ".") {
            command.to_owned()
        } else {
            // An explicit relative path avoids changing directories via the user's CDPATH.
            format!("cd ./{path} && {command}")
        }
    };
    let candidate = command::classify(&dir, run, |command| {
        let action = super::Action::Run(in_dir(command));
        local.iter().any(|rule| rule.action == action)
    })?;
    Ok((in_dir(&candidate.command), candidate.timeout))
}
