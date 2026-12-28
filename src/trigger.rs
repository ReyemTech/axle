//! Event triggers (`work.triggers`): rules that turn an event into a task. An `on: webhook`
//! rule matches the JSON body of a signed `POST /hooks/task/{hook_id}`; its `where`,
//! `contains`, `key` and `pick` are JSON pointers (RFC 6901, `/issue/id`) read with
//! [`serde_json::Value::pointer`]. There is no template language: the owner's title and body
//! are used as written, and event text only ever appears framed as untrusted data.
//! `ci_failed` and `security_alert` rules run in `delivery::github::event_rules`.

use serde_json::Value;

use crate::domain::Priority;

/// The events a rule can be `on`.
pub const ON: &[&str] = &["webhook", "ci_failed", "security_alert"];

/// One `work.triggers` entry, read (`Effective::triggers`).
#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub name: String,
    pub on: String,
    pub title: String,
    pub body: String,
    /// The pointer whose value says which events are the same thing (one open task each).
    pub key: Option<String>,
    /// Pointer to value: the event's value there must equal it.
    pub r#where: Vec<(String, Value)>,
    /// Pointer to substring: the event's value there must contain it.
    pub contains: Vec<(String, String)>,
    /// Pointers whose values are copied, framed, into the task's body.
    pub pick: Vec<String>,
    pub priority: Priority,
    pub job: Option<String>,
    /// Minimum GitHub alert severity for `security_alert` rules (`low` by default).
    pub min_severity: Option<String>,
}

/// The value at `pointer` as text: a string as it is, anything else (but null) as JSON.
pub fn text_at(event: &Value, pointer: &str) -> Option<String> {
    match event.pointer(pointer)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        v => Some(v.to_string()),
    }
}

impl Rule {
    /// Whether `event` matches: every `where` equals, every `contains` is contained, and
    /// the `key`, when the rule has one, is there.
    pub fn matches(&self, event: &Value) -> bool {
        self.r#where
            .iter()
            .all(|(p, want)| event.pointer(p) == Some(want))
            && self
                .contains
                .iter()
                .all(|(p, part)| text_at(event, p).is_some_and(|s| s.contains(part.as_str())))
            && self
                .key
                .as_deref()
                .is_none_or(|k| text_at(event, k).is_some())
    }
}

/// The first `on: webhook` rule `event` matches.
pub fn first_webhook_match<'a>(rules: &'a [Rule], event: &Value) -> Option<&'a Rule> {
    rules.iter().find(|r| r.on == "webhook" && r.matches(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(name: &str) -> Rule {
        Rule {
            name: name.into(),
            on: "webhook".into(),
            title: "t".into(),
            body: String::new(),
            key: None,
            r#where: vec![],
            contains: vec![],
            pick: vec![],
            priority: Priority::Normal,
            job: None,
            min_severity: None,
        }
    }

    #[test]
    fn where_contains_and_key_all_must_match() {
        let event = json!({"action": "opened", "issue": {"id": 7, "title": "Login is broken"}});
        let mut r = rule("a");
        r.r#where = vec![("/action".into(), json!("opened"))];
        r.contains = vec![("/issue/title".into(), "broken".into())];
        r.key = Some("/issue/id".into());
        assert!(r.matches(&event));
        let mut other = r.clone();
        other.r#where = vec![("/action".into(), json!("closed"))];
        assert!(!other.matches(&event));
        let mut other = r.clone();
        other.contains = vec![("/issue/title".into(), "fine".into())];
        assert!(!other.matches(&event));
        let mut other = r.clone();
        other.key = Some("/issue/missing".into());
        assert!(!other.matches(&event));
        // A where value compares as JSON: the number 7 is not the string "7".
        let mut other = rule("b");
        other.r#where = vec![("/issue/id".into(), json!("7"))];
        assert!(!other.matches(&event));
        other.r#where = vec![("/issue/id".into(), json!(7))];
        assert!(other.matches(&event));
        // contains reads a number as its JSON text.
        other.contains = vec![("/issue/id".into(), "7".into())];
        assert!(other.matches(&event));
    }

    #[test]
    fn the_first_matching_webhook_rule_wins() {
        let event = json!({"kind": "x"});
        let mut ci = rule("ci");
        ci.on = "ci_failed".into();
        let mut no = rule("no");
        no.r#where = vec![("/kind".into(), json!("y"))];
        let rules = vec![ci, no, rule("yes"), rule("later")];
        assert_eq!(first_webhook_match(&rules, &event).unwrap().name, "yes");
        assert!(first_webhook_match(&rules[..2], &event).is_none());
    }

    #[test]
    fn text_at_reads_strings_raw_and_the_rest_as_json() {
        let event = json!({"s": "a\"b", "n": 1, "o": {"k": [1]}, "z": null});
        assert_eq!(text_at(&event, "/s").unwrap(), "a\"b");
        assert_eq!(text_at(&event, "/n").unwrap(), "1");
        assert_eq!(text_at(&event, "/o").unwrap(), r#"{"k":[1]}"#);
        assert_eq!(text_at(&event, "/z"), None);
        assert_eq!(text_at(&event, "/nope"), None);
    }
}
