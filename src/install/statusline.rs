//! The Claude Code statusline reader `axl install --statusline` sets up (autonomy design,
//! "Collecting Claude Code limits"): `statusLine.command` in `~/.claude/settings.json`
//! becomes `<axl> statusline`, which runs the user's own statusline unchanged and, on the
//! side, writes the rate-limit windows Claude Code passes it. Every other field of the
//! `statusLine` object (`padding`, `refreshInterval`, …) is kept. The original value is
//! recorded in the install manifest; uninstall puts it back, unless the line was changed by
//! hand since, which is left alone.

use std::path::Path;

use jsonc_parser::cst::CstInputValue;
use serde_json::Value;

use super::EditError;
use super::fsutil::FileEdit;
use super::jsonc::{self, object, string};

/// `<axl> statusline`, the axl path as a shell word.
pub fn command(axl: &Path) -> String {
    format!(
        "{} statusline",
        super::claude_code::shell_word(&axl.display().to_string())
    )
}

/// Whether `cmd` runs `axl statusline` (any axl path, quoted or not).
pub fn is_axl_statusline(cmd: &str) -> bool {
    let cmd = cmd.trim();
    let Some(prog) = cmd.strip_suffix("statusline") else {
        return false;
    };
    let prog = prog.trim_end();
    if prog.len() == cmd.len() - "statusline".len() {
        // No space before `statusline`.
        return false;
    }
    let prog = prog.trim_matches(['"', '\'']);
    prog.rsplit('/').next() == Some("axl")
}

/// The `statusLine` value of a settings text, when it has one.
fn current(text: &str) -> Option<Value> {
    let root = jsonc_parser::cst::CstRootNode::parse(text, &Default::default()).ok()?;
    root.object_value()?.get("statusLine")?.to_serde_value()
}

/// Whether a `statusLine` value runs `axl statusline`.
pub fn is_ours(v: &Value) -> bool {
    v.get("command")
        .and_then(Value::as_str)
        .is_some_and(is_axl_statusline)
}

fn to_input(v: &Value) -> CstInputValue {
    match v {
        Value::Null => CstInputValue::Null,
        Value::Bool(b) => CstInputValue::Bool(*b),
        Value::Number(n) => CstInputValue::Number(n.to_string()),
        Value::String(s) => CstInputValue::String(s.clone()),
        Value::Array(a) => CstInputValue::Array(a.iter().map(to_input).collect()),
        Value::Object(o) => {
            CstInputValue::Object(o.iter().map(|(k, v)| (k.clone(), to_input(v))).collect())
        }
    }
}

/// What install does to `settings`: the edit, and the `statusLine` it found (`None`: none).
/// `Ok(None)` when it already runs `axl statusline`.
pub fn plan_install(
    settings: &Path,
    axl: &Path,
) -> Result<Option<(FileEdit, Option<Value>)>, EditError> {
    let cmd = command(axl);
    let snippet = format!(
        "\"statusLine\": {{\"type\": \"command\", \"command\": \"{cmd}\"}} (keep your own \
         command in the install manifest's `statusline.original`)"
    );
    let before = super::claude_code::read(settings)?;
    let text = before.as_deref().unwrap_or("");
    let (root, obj) = jsonc::parse_object(settings, text, &snippet)?;
    let original = if text.trim().is_empty() {
        None
    } else {
        current(text)
    };
    if original.as_ref().is_some_and(is_ours) {
        return Ok(None);
    }
    let manual = |reason: &str| EditError::NeedsManual {
        file: settings.to_path_buf(),
        reason: reason.to_string(),
        snippet: snippet.clone(),
    };
    match &original {
        None => {
            obj.append(
                "statusLine",
                object(vec![("type", string("command")), ("command", string(&cmd))]),
            );
        }
        Some(Value::Object(_)) => {
            let sl = obj
                .object_value("statusLine")
                .ok_or_else(|| manual("`statusLine` could not be edited"))?;
            match sl.get("command") {
                Some(p) => p.set_value(string(&cmd)),
                None => {
                    sl.append("command", string(&cmd));
                }
            }
            match sl.get("type") {
                Some(p) if p.to_serde_value() == Some(Value::from("command")) => {}
                Some(p) => p.set_value(string("command")),
                None => {
                    sl.insert(0, "type", string("command"));
                }
            }
        }
        Some(_) => return Err(manual("`statusLine` is not an object")),
    }
    Ok(Some((
        FileEdit {
            path: settings.to_path_buf(),
            before,
            after: Some(root.to_string()),
        },
        original,
    )))
}

/// What uninstall does to `settings`: put `original` back (or remove `statusLine` when there
/// was none). `Ok(None)` when the line no longer runs `axl statusline` (changed by hand, or
/// gone): it is left alone.
pub fn plan_uninstall(
    settings: &Path,
    original: Option<&Value>,
) -> Result<Option<FileEdit>, EditError> {
    let Some(before) = super::claude_code::read(settings)? else {
        return Ok(None);
    };
    if !current(&before).as_ref().is_some_and(is_ours) {
        return Ok(None);
    }
    let (root, obj) = jsonc::parse_object(settings, &before, "")?;
    let Some(prop) = obj.get("statusLine") else {
        return Ok(None);
    };
    match original {
        None => prop.remove(),
        Some(Value::Object(orig)) => match obj.object_value("statusLine") {
            // Field by field, so the file reads as it did before.
            Some(sl) => {
                for p in sl.properties() {
                    let name = p.name().and_then(|n| n.decoded_value().ok());
                    if name.as_deref().is_some_and(|n| !orig.contains_key(n)) {
                        p.remove();
                    }
                }
                for (k, v) in orig {
                    match sl.get(k) {
                        Some(p) if p.to_serde_value().as_ref() == Some(v) => {}
                        Some(p) => p.set_value(to_input(v)),
                        None => {
                            sl.append(k, to_input(v));
                        }
                    }
                }
            }
            None => prop.set_value(to_input(&Value::Object(orig.clone()))),
        },
        Some(v) => prop.set_value(to_input(v)),
    }
    Ok(Some(FileEdit {
        path: settings.to_path_buf(),
        before: Some(before),
        after: Some(root.to_string()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_axl_statusline() {
        assert!(is_axl_statusline("axl statusline"));
        assert!(is_axl_statusline("/opt/axl/bin/axl statusline"));
        assert!(is_axl_statusline("'/Users/a b/axl' statusline"));
        assert!(!is_axl_statusline("axlstatusline"));
        assert!(!is_axl_statusline("~/.claude/statusline"));
        assert!(!is_axl_statusline("mytool statusline"));
        assert_eq!(command(Path::new("/opt/axl")), "/opt/axl statusline");
    }
}
