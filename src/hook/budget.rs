//! The one output budget every hook keeps. Claude Code reads at most about 10,000 characters
//! of a hook's stdout and cuts the rest *before* parsing it, so a longer answer arrives as
//! broken JSON ("Unterminated string") and the whole injection is lost. Every hook therefore
//! measures its serialized output (JSON escaping included) against [`BUDGET`] and fills it in
//! priority order; [`enforce`] is the backstop that replaces anything still too long with a
//! short pointer.
//!
//! Lengths are counted in UTF-8 bytes, never fewer than the UTF-16 units Claude Code counts,
//! so the budget holds whatever the text's script.

use serde_json::{Value, json};

use super::{Item, framed};

/// The most a hook prints on stdout, serialized, newline excluded.
pub const BUDGET: usize = 8_000;

/// What `"\n\n"` (between the parts of one context) costs once escaped.
pub const PART_SEP: usize = 4;
/// What `"\n"` (between the lines of one block) costs once escaped.
pub const LINE_SEP: usize = 2;

/// What a hook prints instead of an answer that still does not fit.
pub const OVERFLOW: &str = "Axle had more to show this session than fits in one hook \
     (over 8,000 characters), so it is left out. Call the axle `whoami` tool, then \
     `fetch_inbox` for your unread mail and `task_list` for the tasks you hold.";

/// The bytes `s` takes inside a JSON string, quotes excluded.
pub fn json_len(s: &str) -> usize {
    serde_json::to_string(s).map_or(usize::MAX / 4, |j| j.len() - 2)
}

/// The bytes left in the budget for the text of a `hookSpecificOutput` whose other fields
/// are `fields` (the text field itself empty).
pub fn room(event: &str, fields: &[(&str, &str)]) -> usize {
    let mut inner = serde_json::Map::new();
    inner.insert("hookEventName".into(), json!(event));
    for (k, v) in fields {
        inner.insert((*k).into(), json!(v));
    }
    let empty = json!({ "hookSpecificOutput": inner }).to_string().len();
    BUDGET.saturating_sub(empty)
}

/// Takes `cost` from `left` when it fits; `false` (and `left` untouched) when it does not.
pub fn take(left: &mut usize, cost: usize) -> bool {
    if cost <= *left {
        *left -= cost;
        true
    } else {
        false
    }
}

/// The longest prefix of `s` whose escaped length fits `room`, cut at its last line break
/// when it has one in its second half, else at a character.
pub fn prefix(s: &str, room: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    let mut buf = [0u8; 4];
    for (i, c) in s.char_indices() {
        let cost = json_len(c.encode_utf8(&mut buf));
        if used + cost > room {
            break;
        }
        used += cost;
        end = i + c.len_utf8();
    }
    let cut = &s[..end];
    if end == s.len() {
        return cut;
    }
    match cut.rfind('\n') {
        Some(nl) if nl >= end / 2 => &cut[..nl],
        _ => cut,
    }
}

/// The unread-mail block fitted to `room` escaped bytes: a count line, one line per listed
/// message and, when some are left out, `…and N more; use fetch_inbox to read them.`
/// `picked` is in display order (`ordered`: urgent, high, newest). The human's own messages
/// are listed first and are never left out for anyone else's; the others fill what is left,
/// at most `max` of them (the human's take bytes, never these slots). `None` when not even the count fits. Only the returned
/// messages were shown.
pub(super) fn fit_mail<'a>(
    picked: &[&'a Item],
    max: usize,
    room: usize,
) -> Option<(String, Vec<&'a Item>)> {
    if picked.is_empty() {
        return None;
    }
    let total = picked.len();
    let header = format!("{total} unread axl message(s):");
    let closing = |n: usize| format!("…and {n} more; use fetch_inbox to read them.");
    let mut left = room;
    // The count line and the longest closing line are always reserved.
    if !take(
        &mut left,
        json_len(&header) + LINE_SEP + json_len(&closing(total)),
    ) {
        return None;
    }
    let lines: Vec<String> = picked.iter().map(|i| entry(i)).collect();
    let mut shown = vec![false; total];
    // Only the others count toward `max`.
    let mut others = 0;
    for human in [true, false] {
        for (n, i) in picked.iter().enumerate() {
            if i.from_human != human || (!human && others >= max) {
                continue;
            }
            if take(&mut left, LINE_SEP + json_len(&lines[n])) {
                shown[n] = true;
                others += usize::from(!human);
            }
        }
    }
    let mut out = vec![header];
    let mut listed = Vec::new();
    for (n, i) in picked.iter().enumerate() {
        if shown[n] {
            out.push(lines[n].clone());
            listed.push(*i);
        }
    }
    if listed.len() < total {
        out.push(closing(total - listed.len()));
    }
    Some((out.join("\n"), listed))
}

/// One listed message.
fn entry(i: &Item) -> String {
    let preview = super::clean(&i.preview, super::PREVIEW_CHARS);
    format!("{}. Use fetch_inbox to read.", framed(i, Some(&preview)))
}

/// The backstop: `stdout` as it is when it fits the budget; else the same answer with its
/// text (`additionalContext`, `permissionDecisionReason`, `reason` or Cursor's
/// `followup_message`) replaced by [`OVERFLOW`]; `None` (print nothing) when that is not
/// possible.
pub fn enforce(stdout: String) -> Option<String> {
    if stdout.len() <= BUDGET {
        return Some(stdout);
    }
    let mut v: Value = serde_json::from_str(&stdout).ok()?;
    let mut replaced = false;
    for path in [
        "/hookSpecificOutput/additionalContext",
        "/hookSpecificOutput/permissionDecisionReason",
        "/reason",
        "/followup_message",
    ] {
        if let Some(text) = v.pointer_mut(path).filter(|t| t.is_string()) {
            *text = json!(OVERFLOW);
            replaced = true;
        }
    }
    let out = v.to_string();
    (replaced && out.len() <= BUDGET).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_len_counts_escapes() {
        assert_eq!(json_len("ab"), 2);
        assert_eq!(json_len("a\nb\"c\\"), 9);
        assert_eq!(json_len("\u{1}"), 6);
        assert_eq!(json_len("é…"), 5);
    }

    #[test]
    fn room_subtracts_the_envelope() {
        let empty = r#"{"hookSpecificOutput":{"additionalContext":"","hookEventName":"X"}}"#;
        assert_eq!(
            room("X", &[("additionalContext", "")]),
            BUDGET - empty.len()
        );
    }

    #[test]
    fn prefix_fits_and_prefers_a_line() {
        assert_eq!(prefix("abc", 10), "abc");
        assert_eq!(prefix("abcdef", 3), "abc");
        assert_eq!(
            prefix("ab\ncdef", 6),
            "ab",
            "a line break in the second half"
        );
        assert_eq!(prefix("\"\"\"", 4), "\"\"");
        assert_eq!(prefix("ééé", 5), "éé");
        assert_eq!(
            prefix("x\nyyyyyyyyyy", 8),
            "x\nyyyyy",
            "too early a break is ignored"
        );
    }

    fn item(id: usize, human: bool, importance: &str) -> Item {
        serde_json::from_value(json!({
            "id": format!("m{id}"), "from": "p/linux/codex", "from_human": human,
            "subject": "s".repeat(80), "project": "p", "importance": importance,
            "preview": "\"x\"\n".repeat(100),
        }))
        .unwrap()
    }

    #[test]
    fn fit_mail_keeps_the_human_first_and_the_room() {
        let mut items: Vec<Item> = (0..40).map(|n| item(n, false, "urgent")).collect();
        items.push(item(99, true, "normal"));
        let picked: Vec<&Item> = super::super::ordered(items.iter().collect());
        let (text, shown) = fit_mail(&picked, 5, 2_000).unwrap();
        assert!(json_len(&text) <= 2_000, "{}", json_len(&text));
        assert!(
            shown.iter().any(|i| i.id == "m99"),
            "the human's message is listed"
        );
        assert!(shown.len() < 6, "{}", shown.len());
        assert!(
            text.ends_with(&format!(
                "…and {} more; use fetch_inbox to read them.",
                41 - shown.len()
            )),
            "{text}"
        );
        // The human's messages never take the others' slots: up to `max` others still fit.
        let mut many: Vec<Item> = (0..8).map(|n| item(n, false, "urgent")).collect();
        many.extend((10..16).map(|n| item(n, true, "normal")));
        let picked: Vec<&Item> = super::super::ordered(many.iter().collect());
        let (_, shown) = fit_mail(&picked, 5, BUDGET).unwrap();
        assert_eq!(shown.iter().filter(|i| i.from_human).count(), 6);
        assert_eq!(shown.iter().filter(|i| !i.from_human).count(), 5);
        // A room too small for the count line lists nothing.
        assert!(fit_mail(&picked, 5, 20).is_none());
        assert!(fit_mail(&[], 5, 2_000).is_none());
    }

    #[test]
    fn enforce_replaces_the_text() {
        let small =
            json!({"hookSpecificOutput": {"hookEventName": "X", "additionalContext": "hi"}})
                .to_string();
        assert_eq!(enforce(small.clone()), Some(small));
        let big = "\"".repeat(BUDGET);
        for v in [
            json!({"hookSpecificOutput": {"hookEventName": "X", "additionalContext": big}}),
            json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                   "permissionDecision": "deny", "permissionDecisionReason": big}}),
            json!({"decision": "block", "reason": big}),
            json!({"followup_message": big}),
        ] {
            let out = enforce(v.to_string()).unwrap();
            assert!(out.len() <= BUDGET);
            assert!(out.contains("fetch_inbox"), "{out}");
        }
        assert_eq!(enforce(json!({"other": big}).to_string()), None);
        assert_eq!(enforce("x".repeat(BUDGET + 1)), None);
    }
}
