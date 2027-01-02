//! Config file changes and refusals as rows, in words: what the Settings page and the Needs
//! you cards (`service::needs`) both show of an open change or a refused file.

use serde_json::Value;

use crate::domain::ProjectId;
use crate::service::config_files::{self, subject_of};

/// A config file's change to a gated key, waiting for the owner's Approve or Reject.
pub struct PendingRow {
    pub id: String,
    /// The file in words: "the workspace repo's axle.toml".
    pub file: &'static str,
    /// The file's commit, short.
    pub commit: String,
    /// The value in force (the last approved) and the file's, as compact JSON; `None`: not
    /// set.
    pub from: Option<String>,
    pub to: Option<String>,
    /// The live repo-local rules an `extension_enable` change moves, with their text.
    pub rules: Vec<RuleChange>,
    /// A registry subscription or extension change: reviewed on the Registry tab, which
    /// checks the registry entries the owner saw.
    pub registry: bool,
}

/// A live `local.*` rule an `extension_enable` change adds to, removes from or edits in
/// `extensions.live_rules`.
#[derive(Debug)]
pub struct RuleChange {
    pub name: String,
    /// `added`, `removed` or `changed`, for tests and styling.
    pub change: &'static str,
    /// What approving does to it, in words.
    pub words: &'static str,
    /// The rule as last approved into the live list, and as this change would approve it.
    pub before: RuleSide,
    pub after: RuleSide,
}

/// One side of a [`RuleChange`]: the rule's text, or why there is none.
#[derive(Debug)]
pub struct RuleSide {
    pub text: Option<RuleText>,
    pub note: &'static str,
}

/// A rule's `when`, `action` and `permissions`, as TOML a repo file would write.
#[derive(Debug)]
pub struct RuleText {
    pub when: String,
    pub action: String,
    pub permissions: String,
}

/// The live local rules change `c` moves (`extensions.live_rules` in its from and to
/// values), with their text from the project's applied repo file in `live`: the edited text
/// is its `local_rules`, the approved one its `pinned_rules` (`config_files::pinned_rule`).
pub fn rule_changes(
    c: &crate::store::PendingChange,
    live: &[crate::store::ConfigSnapshot],
) -> Vec<RuleChange> {
    let Some((Some(project), _)) = subject_of(&c.subject).filter(|_| c.kind == "extension_enable")
    else {
        return Vec::new();
    };
    let parsed = live
        .iter()
        .find(|s| {
            s.project_id == Some(project.as_uuid())
                && s.path == crate::settings::ConfigFile::Repo.path()
        })
        .and_then(|s| s.parsed_json.as_ref());
    let pins = |v: &Option<Value>| {
        v.as_ref()
            .and_then(|v| v["live_rules"].as_object())
            .cloned()
            .unwrap_or_default()
    };
    let (old, new) = (pins(&c.from_value), pins(&c.to_value));
    let side = |name: &str, sum: Option<&Value>| match sum {
        None => RuleSide {
            text: None,
            note: "Not in the live list.",
        },
        Some(sum) => RuleSide {
            text: parsed
                .and_then(|p| config_files::pinned_rule(p, name, sum))
                .map(|r| RuleText {
                    when: toml_inline(&r["when"]),
                    action: toml_inline(&r["action"]),
                    permissions: r["permissions"]
                        .as_array()
                        .filter(|a| !a.is_empty())
                        .map_or("none".into(), |a| {
                            a.iter().map(toml_inline).collect::<Vec<_>>().join(", ")
                        }),
                }),
            note: "Its text was not recorded.",
        },
    };
    let mut names: Vec<&String> = old.keys().chain(new.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|n| old.get(*n) != new.get(*n))
        .map(|n| {
            let (change, words) = match (old.contains_key(n), new.contains_key(n)) {
                (false, _) => ("added", "Goes live: approving lets it act."),
                (_, false) => ("removed", "Leaves live: approving stops it acting."),
                _ => (
                    "changed",
                    "Edited: until you approve it only records (shadow); approving lets the new text act.",
                ),
            };
            RuleChange {
                name: n.clone(),
                change,
                words,
                before: side(n, old.get(n)),
                after: side(n, new.get(n)),
            }
        })
        .collect()
}

/// `v` as an inline TOML value: `{ "change.files" = { gt = 1 } }`.
fn toml_inline(v: &Value) -> String {
    match v {
        Value::Null => "not set".into(),
        Value::String(s) => toml_edit::Value::from(s.as_str()).to_string().trim().into(),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(toml_inline).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(o) => format!(
            "{{ {} }}",
            o.iter()
                .map(|(k, v)| format!(
                    "{} = {}",
                    toml_edit::Key::new(k).display_repr(),
                    toml_inline(v)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

/// The file of a config layer in words.
fn file_words(project: Option<ProjectId>) -> &'static str {
    if project.is_some() {
        "this project's .axle/config.toml"
    } else {
        "the workspace repo's axle.toml"
    }
}

/// The first 7 characters of a commit.
pub(crate) fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

/// A config file whose newest version was refused.
pub struct FileError {
    /// "The workspace repo's axle.toml @ abc1234 was refused:".
    pub head: String,
    pub reasons: Vec<String>,
    /// What applies instead, in words.
    pub in_use: String,
}

/// The refused config file `f` in words, with its layer's project (`None`: the workspace
/// repo's); `None` for a registry's or source's snapshot. `live`: the layers in force, for
/// the last good version. Settings and Needs you both show it.
pub fn file_error(
    f: &crate::store::ConfigSnapshot,
    live: &[crate::store::ConfigSnapshot],
) -> Option<(Option<ProjectId>, FileError)> {
    let project = f.project_id.map(ProjectId::from);
    let path = if project.is_some() {
        crate::settings::ConfigFile::Repo
    } else {
        crate::settings::ConfigFile::Workspace
    }
    .path();
    if f.source_id.is_some() || f.path != path {
        return None;
    }
    let files = config_files::file_layers(live, project);
    let good = if project.is_some() {
        files.repo
    } else {
        files.workspace
    };
    let file = file_words(project);
    Some((
        project,
        FileError {
            head: format!(
                "{}{} @ {} was refused:",
                file[..1].to_uppercase(),
                &file[1..],
                short(&f.commit_sha)
            ),
            reasons: f
                .errors
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_string))
                .collect(),
            in_use: match good {
                Some(g) => format!(
                    "The last good version, @ {}, is still in use until a fixed file is merged.",
                    short(&g.commit)
                ),
                None => "No earlier version was applied, so this file sets nothing until a \
                         fixed one is merged."
                    .to_string(),
            },
        },
    ))
}

/// The open change `c` as a row, with its layer's project and its key (`lock` for the lock
/// list); `None` for a subject it cannot read. `live`: the layers in force, for the commit
/// (a newer file would have superseded the change). Settings and Needs you both show it.
pub fn pending_row<'a>(
    c: &'a crate::store::PendingChange,
    live: &[crate::store::ConfigSnapshot],
) -> Option<(Option<ProjectId>, &'a str, PendingRow)> {
    let text = |v: &Option<Value>| v.as_ref().map(Value::to_string);
    let (project, key) = subject_of(&c.subject)?;
    let layer = config_files::file_layers(live, project);
    let layer = if project.is_some() {
        layer.repo
    } else {
        layer.workspace
    };
    let commit = layer.map_or(String::new(), |l| short(&l.commit).to_string());
    Some((
        project,
        key,
        PendingRow {
            id: c.id.to_string(),
            file: file_words(project),
            commit,
            from: text(&c.from_value),
            to: text(&c.to_value),
            rules: rule_changes(c, live),
            registry: matches!(
                c.kind.as_str(),
                "registry_subscription" | "extension_enable"
            ),
        },
    ))
}
