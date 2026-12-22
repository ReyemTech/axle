//! The one compiled-in `registry` rule: it evaluates a project's approved declarative rules
//! (spec `docs/superpowers/specs/2026-12-19-config-as-code-and-registry.md`, section 8).
//!
//! A declarative rule is data: a flat map of field path to one comparison, all of which must
//! hold, and one fixed action. The action is a [`RuleAction`], which has a task note, a PR
//! comment and a label, and nothing else: a declarative rule can never merge, approve or
//! complete, because no value of the type says so. [`parse_rule`] is the one way to build
//! one, and the registry index and `.axle/config.toml` call it when they are read, so a rule
//! with an unknown field path is refused then, not at run time.
//!
//! The rule pass hands the project's rules to `decide` as `extensions["axle.registry"]`
//! ([`EXTENSION_KEY`]). Every rule that matches goes into one `axle.registry` custom action,
//! performed by `registry_handler::RegistryHandler`, which skips the entries in shadow.

use globset::GlobBuilder;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use super::{Action, ActionKind, Decision, RuleContext, RuleId};
use crate::delivery::engine::model::{CrState, PrSnapshot};
use crate::delivery::engine::registry::Rule;
use crate::store::EngineMark;

/// The rule's id.
pub const RULE: &str = "registry";
/// The custom action kind its handler performs.
pub const ACTION_KIND: &str = "axle.registry";
/// Where the rule pass puts the project's rules in `RuleContext::extensions`.
pub const EXTENSION_KEY: &str = "axle.registry";
/// Where the rule pass puts the project's id, whose registry facts `fact.*` paths read.
pub const PROJECT_KEY: &str = "axle.registry.project";
/// The snapshot key registry fact providers write (`service::registry::remote`):
/// `extra.registry.<project>.<extension>.<field>`. Only `fact.*` paths read it.
pub const FACTS_KEY: &str = "registry";
/// The longest note or comment body a rule may carry.
pub const MAX_BODY: usize = 2000;
/// The most conditions one rule may have.
pub const MAX_CONDITIONS: usize = 20;

/// The snapshot fields a condition may read; an `extra.<key>.<field>…` path reads an
/// observer extension's facts instead, and `fact.<owner>.<name>.<field>` a registry fact
/// provider's, for the rule's own project.
pub const FIELDS: &[&str] = &[
    "change.files",
    "change.additions",
    "change.deletions",
    "change.paths",
    "change.title",
    "change.draft",
    "change.author",
    "change.base",
    "change.head",
    "change.merge_state",
    "ci.state",
];

/// The fields read from the PR's file list.
const FILE_FIELDS: &[&str] = &[
    "change.files",
    "change.additions",
    "change.deletions",
    "change.paths",
];

/// One comparison.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmp {
    Eq(Value),
    Ne(Value),
    Gt(f64),
    Lt(f64),
    In(Vec<Value>),
    Matches(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Condition {
    pub path: String,
    pub cmp: Cmp,
}

/// What a declarative rule may do. There is deliberately no merge, approve or complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleAction {
    TaskNote {
        body: String,
    },
    PrComment {
        body: String,
    },
    Label {
        label: String,
    },
    /// Sends the PR key and `payload` to an approved `action` extension of the rule's own
    /// registry (`registry_handler`). Its answer is never acted on.
    RemoteAction {
        extension: String,
        payload: Value,
    },
}

impl RuleAction {
    /// The permission word it is shown with (`docs/extensions.md`).
    pub fn word(&self) -> &'static str {
        match self {
            Self::TaskNote { .. } => "task.note",
            Self::PrComment { .. } => "pr.comment",
            Self::Label { .. } => "pr.label",
            Self::RemoteAction { .. } => "remote.action",
        }
    }

    /// The action as the handler reads it back.
    pub fn to_json(&self) -> Value {
        match self {
            Self::TaskNote { body } | Self::PrComment { body } => {
                json!({ "kind": self.word(), "body": body })
            }
            Self::Label { label } => json!({ "kind": self.word(), "label": label }),
            Self::RemoteAction { extension, payload } => {
                json!({ "kind": self.word(), "extension": extension, "payload": payload })
            }
        }
    }
}

fn known_path(path: &str) -> bool {
    if FIELDS.contains(&path) {
        return true;
    }
    // extra.<key>.<field…>, or fact.<owner>.<name>.<field…>
    let parts: Vec<&str> = path.split('.').collect();
    parts.iter().all(|s| !s.is_empty())
        && match parts[0] {
            // Registry facts are per project: they are read only as `fact.*`.
            "extra" => parts.len() >= 3 && parts[1] != FACTS_KEY,
            "fact" => parts.len() >= 4,
            _ => false,
        }
}

fn parse_cmp(path: &str, v: &Value) -> Result<Cmp, String> {
    let t = v
        .as_object()
        .filter(|t| t.len() == 1)
        .ok_or_else(|| format!("{path} needs exactly one of eq, ne, gt, lt, in, matches"))?;
    let (op, arg) = t.iter().next().expect("one entry");
    let num = || {
        arg.as_f64()
            .ok_or_else(|| format!("{path}.{op} needs a number"))
    };
    Ok(match op.as_str() {
        "eq" => Cmp::Eq(arg.clone()),
        "ne" => Cmp::Ne(arg.clone()),
        "gt" => Cmp::Gt(num()?),
        "lt" => Cmp::Lt(num()?),
        "in" => Cmp::In(
            arg.as_array()
                .cloned()
                .ok_or_else(|| format!("{path}.in needs a list"))?,
        ),
        "matches" => {
            let glob = arg
                .as_str()
                .ok_or_else(|| format!("{path}.matches needs a glob"))?;
            GlobBuilder::new(glob)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("{path}.matches: {e}"))?;
            Cmp::Matches(glob.to_string())
        }
        other => return Err(format!("{path}: unknown comparison {other:?}")),
    })
}

fn parse_body(action: &Map<String, Value>, kind: &str) -> Result<String, String> {
    let body = action
        .get("body")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .ok_or_else(|| format!("a {kind} action needs a body"))?;
    if body.chars().count() > MAX_BODY {
        return Err(format!("a {kind} body is at most {MAX_BODY} characters"));
    }
    Ok(body.to_string())
}

/// Reads a rule's `when` and `action` (an entry's own fields). Every problem is a refusal.
pub fn parse_rule(fields: &Map<String, Value>) -> Result<(Vec<Condition>, RuleAction), String> {
    let when = fields
        .get("when")
        .and_then(Value::as_object)
        .filter(|w| !w.is_empty())
        .ok_or("a rule needs a when table with at least one condition")?;
    if when.len() > MAX_CONDITIONS {
        return Err(format!("a rule has at most {MAX_CONDITIONS} conditions"));
    }
    let mut conditions = Vec::new();
    for (path, v) in when {
        if !known_path(path) {
            return Err(format!(
                "unknown field {path:?}: use one of {}, extra.<key>.<field> or fact.<extension>.<field>",
                FIELDS.join(", ")
            ));
        }
        conditions.push(Condition {
            path: path.clone(),
            cmp: parse_cmp(path, v)?,
        });
    }
    let action = fields
        .get("action")
        .and_then(Value::as_object)
        .ok_or("a rule needs an action table")?;
    let kind = action.get("kind").and_then(Value::as_str).unwrap_or("");
    let allowed: &[&str] = match kind {
        "task.note" | "pr.comment" => &["kind", "body"],
        "pr.label" => &["kind", "label"],
        "remote.action" => &["kind", "extension", "payload"],
        "merge" | "approve" | "complete" | "pr.merge" | "pr.approve" | "task.complete" => {
            return Err(format!(
                "a declarative rule can never {}; use task.note, pr.comment or pr.label",
                kind.rsplit('.').next().unwrap_or(kind)
            ));
        }
        other => {
            return Err(format!(
                "unknown action {other:?}: use task.note, pr.comment, pr.label or remote.action"
            ));
        }
    };
    if let Some(k) = action.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("a {kind} action has no field {k:?}"));
    }
    let action = match kind {
        "task.note" => RuleAction::TaskNote {
            body: parse_body(action, kind)?,
        },
        "pr.comment" => RuleAction::PrComment {
            body: parse_body(action, kind)?,
        },
        "remote.action" => {
            let extension = action
                .get("extension")
                .and_then(Value::as_str)
                .filter(|n| crate::service::registry::valid_name(n) && !n.starts_with("local."))
                .ok_or("a remote.action needs the extension = \"<owner>.<name>\" it sends to")?;
            let payload = match action.get("payload") {
                None => json!({}),
                Some(p @ Value::Object(_)) if p.to_string().len() <= MAX_BODY => p.clone(),
                Some(_) => {
                    return Err(format!(
                        "a remote.action payload is a table of at most {MAX_BODY} bytes"
                    ));
                }
            };
            RuleAction::RemoteAction {
                extension: extension.to_string(),
                payload,
            }
        }
        _ => {
            let label = action
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if label.is_empty()
                || label.chars().count() > 50
                || label.contains(',')
                || label.chars().any(char::is_control)
            {
                return Err(
                    "a pr.label action needs a label of 1 to 50 characters, no commas".into(),
                );
            }
            RuleAction::Label {
                label: label.to_string(),
            }
        }
    };
    Ok((conditions, action))
}

/// A rule must declare the permission its action needs, so the approval screen shows the
/// write it grants and a change of action is a change of permissions.
pub fn check_permission(action: &RuleAction, permissions: &[&str]) -> Result<(), String> {
    if permissions.contains(&action.word()) {
        Ok(())
    } else {
        Err(format!(
            "a {} action needs permissions = [\"{}\"]",
            action.word(),
            action.word()
        ))
    }
}

/// The value at `path` on `s`; `None` when it is not there (a missing fact). `fact.*` paths
/// read `project`'s registry facts.
fn field(s: &PrSnapshot, path: &str, project: Option<&str>) -> Option<Value> {
    let c = &s.change;
    let sum = |f: fn(&crate::delivery::engine::model::ChangedFile) -> i64| {
        json!(c.files.iter().map(f).sum::<i64>())
    };
    // A cut-short file list would give a wrong count or miss a path: no file field then.
    if FILE_FIELDS.contains(&path) && !c.files_complete {
        return None;
    }
    Some(match path {
        "change.files" => json!(c.files.len()),
        "change.additions" => sum(|f| f.additions),
        "change.deletions" => sum(|f| f.deletions),
        "change.paths" => json!(c.files.iter().map(|f| &f.path).collect::<Vec<_>>()),
        "change.title" => json!(c.title),
        "change.draft" => json!(c.draft),
        "change.author" => json!(c.author.as_ref()?.login),
        "change.base" => json!(c.target_branch),
        "change.head" => json!(c.source_branch),
        "change.merge_state" => json!(c.merge_state.as_str()),
        "ci.state" => json!(s.checks.rollup.as_str()),
        _ if path.starts_with("fact.") => {
            let mut parts = path["fact.".len()..].split('.');
            let name = format!("{}.{}", parts.next()?, parts.next()?);
            let mut v = s.extra.get(FACTS_KEY)?.get(project?)?.get(&name)?;
            for p in parts {
                v = v.get(p)?;
            }
            v.clone()
        }
        _ => {
            let mut parts = path.strip_prefix("extra.")?.split('.');
            let mut v = s.extra.get(parts.next()?)?;
            for p in parts {
                v = v.get(p)?;
            }
            v.clone()
        }
    })
}

fn glob_match(glob: &str, v: &Value) -> bool {
    let Some(text) = v.as_str() else { return false };
    GlobBuilder::new(glob)
        .literal_separator(true)
        .build()
        .is_ok_and(|g| g.compile_matcher().is_match(text))
}

/// Whether `c` holds on `s`. A missing field is false. A list field (`change.paths`, or a
/// list fact) holds when any element does; `gt` and `lt` compare its length.
pub fn holds(s: &PrSnapshot, c: &Condition) -> bool {
    holds_for(s, c, None)
}

/// [`holds`], with `fact.*` paths reading `project`'s registry facts.
pub fn holds_for(s: &PrSnapshot, c: &Condition, project: Option<&str>) -> bool {
    let Some(v) = field(s, &c.path, project) else {
        return false;
    };
    let items: Vec<&Value> = match &v {
        Value::Array(a) => a.iter().collect(),
        one => vec![one],
    };
    let number = || match &v {
        Value::Array(a) => Some(a.len() as f64),
        other => other.as_f64(),
    };
    match &c.cmp {
        Cmp::Eq(x) => items.contains(&x),
        Cmp::Ne(x) => !items.contains(&x),
        Cmp::Gt(n) => number().is_some_and(|v| v > *n),
        Cmp::Lt(n) => number().is_some_and(|v| v < *n),
        Cmp::In(list) => items.iter().any(|i| list.contains(i)),
        Cmp::Matches(glob) => items.iter().any(|i| glob_match(glob, i)),
    }
}

fn digest(v: &Value) -> String {
    Sha256::digest(v.to_string().as_bytes())
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The compiled-in `registry` rule.
pub struct RegistryRule;

impl Rule for RegistryRule {
    fn id(&self) -> &'static str {
        RULE
    }

    fn label(&self) -> &'static str {
        "Registry rules"
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext<'_>,
        _now: OffsetDateTime,
    ) -> Decision {
        let rule = RuleId(RULE);
        if ctx.task.is_none() || s.change.state != CrState::Open {
            return Decision::skip(
                rule,
                "registry rules act on open pull requests linked to a task",
            );
        }
        let rules = ctx
            .extensions
            .get(EXTENSION_KEY)
            .and_then(Value::as_array)
            .filter(|r| !r.is_empty());
        let Some(rules) = rules else {
            return Decision::skip(rule, "the project has no approved declarative rules");
        };
        let project = ctx.extensions.get(PROJECT_KEY).and_then(Value::as_str);
        let mut matched = Vec::new();
        for r in rules {
            let Some(fields) = r.as_object() else {
                continue;
            };
            // Checked when it was read; one that no longer parses is left out.
            let Ok((conditions, action)) = parse_rule(fields) else {
                continue;
            };
            if conditions.iter().all(|c| holds_for(s, c, project)) {
                matched.push(json!({
                    "name": r["name"],
                    "registry": r["registry"],
                    "version": r["version"],
                    "checksum": r["checksum"],
                    "permissions": r["permissions"],
                    "mode": if r["live"].as_bool() == Some(true) { "live" } else { "shadow" },
                    "action": action.to_json(),
                }));
            }
        }
        if matched.is_empty() {
            return Decision::skip(rule, "no declarative rule matches");
        }
        let entries = Value::Array(matched);
        let key = format!(
            "registry:{}/{}#{}@{}:{}",
            s.repo.host,
            s.repo.path,
            s.change.number,
            s.change.head_sha,
            digest(&entries)
        );
        let names: Vec<&str> = entries
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["name"].as_str())
            .collect();
        let action = Action {
            rule,
            kind: ActionKind::Custom {
                kind: ACTION_KIND.to_string(),
                payload: json!({ "entries": entries }),
            },
            reason: format!("declarative rules match: {}", names.join(", ")),
            idempotency_key: key.clone(),
        };
        let done = marks.iter().any(|m| {
            m.rule == RULE
                && m.head_sha.eq_ignore_ascii_case(&s.change.head_sha)
                && m.detail["key"].as_str() == Some(key.as_str())
        });
        if done {
            Decision::satisfied(rule, "the matching declarative rules acted on this head")
        } else {
            Decision::Act(action)
        }
    }
}
