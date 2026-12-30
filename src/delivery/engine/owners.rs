//! Which rules the engine performs and which it only records.
//!
//! - **A built-in rule** always runs on the engine: there is no other system to act for it
//!   (the old poller was removed in DE 8/8). A `delivery.engine_rules` entry for a built-in
//!   rule is ignored; the Engine page says so.
//! - **An embedder's rule** is recorded only (`shadow`) unless `delivery.engine_rules` sets
//!   it to `engine`. `poller`, a word from before DE 8/8, reads as `shadow`.

use crate::settings::Effective;

/// The built-in rules.
pub const BUILTIN_RULES: [&str; 17] = [
    "ci_note",
    "blocked_clean_note",
    "findings_note",
    "review_round",
    "stack_retarget",
    "conflict_note",
    "auto_complete",
    "stage_merged",
    "release_stage",
    "deploy_stage",
    "dequeue_note",
    "auto_merge",
    "stack_register",
    "stack_order",
    "pr_labels",
    "pr_checklist",
    "registry",
];

/// Describes a built-in rule for the engine API and Registry tab. `configuration` names a
/// non-settings configuration mechanism; custom rules have a neutral fallback.
pub fn metadata(rule: &str) -> (&'static str, &'static [&'static str], &'static str) {
    match rule {
        "ci_note" => (
            "Reports failed or pending CI checks on task pull requests.",
            &[],
            "",
        ),
        "blocked_clean_note" => (
            "Asks the owner of a blocked task to review the wait once its pull request is clean.",
            &[],
            "",
        ),
        "findings_note" => (
            "Notifies task owners about unresolved review threads and outstanding change requests on their pull requests.",
            &[],
            "",
        ),
        "review_round" => (
            "Requests and tracks automated review rounds.",
            &[
                "review.max_rounds",
                "review.request_as",
                "review.request_message",
            ],
            "",
        ),
        "stack_retarget" => (
            "Retargets stacked pull requests when their base changes.",
            &["delivery.retarget_stacked"],
            "",
        ),
        "conflict_note" => (
            "Explains merge conflicts and records conflict status.",
            &[],
            "",
        ),
        "auto_complete" => (
            "Completes tasks when their pull requests meet completion conditions.",
            &["delivery.auto_complete"],
            "",
        ),
        "stage_merged" => (
            "Moves tasks to merged when their pull request merges.",
            &[],
            "Project delivery stages",
        ),
        "release_stage" => (
            "Tracks a task's release stage.",
            &[],
            "Project delivery stages",
        ),
        "deploy_stage" => (
            "Tracks a task's deployment stage.",
            &[],
            "Project delivery stages",
        ),
        "dequeue_note" => ("Posts task context when work leaves the queue.", &[], ""),
        "auto_merge" => (
            "Merges eligible pull requests under the configured policy.",
            &[
                "delivery.auto_merge",
                "delivery.auto_merge_tiers",
                "delivery.merge_queue_attempts",
                "delivery.auto_merge_guard",
            ],
            "",
        ),
        "stack_register" => (
            "Registers pull requests as part of a task stack.",
            &["delivery.register_stacks"],
            "",
        ),
        "stack_order" => (
            "Keeps stacked pull requests in dependency order.",
            &["delivery.register_stacks"],
            "",
        ),
        "pr_labels" => (
            "Applies configured labels to task pull requests.",
            &["delivery.pr_labels"],
            "",
        ),
        "pr_checklist" => (
            "Keeps a verification checklist in the body of task pull requests.",
            &["delivery.pr_checklist"],
            "",
        ),
        "registry" => (
            "Runs the project's approved declarative rules (registry and repo-local); each \
             acts only while its approval is live.",
            &[],
            "Registry approvals",
        ),
        _ => ("An embedder supplied rule.", &[], ""),
    }
}

/// Whether `rule` is built in.
pub fn builtin(rule: &str) -> bool {
    BUILTIN_RULES.contains(&rule)
}

/// Who acts for a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Owner {
    /// Nobody acts; the engine records what it would do (an embedder's rule by default).
    Shadow,
    /// The engine acts.
    Engine,
}

impl Owner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::Engine => "engine",
        }
    }

    /// The owner in words, for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Shadow => "Engine records only",
            Self::Engine => "Engine acts",
        }
    }
}

/// The word `e` sets for `rule`, if any.
pub fn configured(e: &Effective, rule: &str) -> Option<String> {
    e.engine_rules().get(rule).cloned()
}

/// Who acts for `rule` under the settings `e` (see the module comment).
pub fn owner(e: &Effective, rule: &str) -> Owner {
    if rule == "pr_labels" {
        return if e.pr_labels_live() {
            Owner::Engine
        } else {
            Owner::Shadow
        };
    }
    if builtin(rule) || configured(e, rule).as_deref() == Some("engine") {
        Owner::Engine
    } else {
        Owner::Shadow
    }
}

/// Why `rule` has the owner it has, in words, for the UI.
pub fn why(e: &Effective, rule: &str) -> String {
    if rule == "pr_labels" {
        return if e.pr_labels_live() {
            "project pull-request label mode is live".to_string()
        } else {
            "project pull-request label mode is shadow".to_string()
        };
    }
    match (builtin(rule), configured(e, rule)) {
        (true, None) => "built-in rule".to_string(),
        (true, Some(w)) => format!("built-in rule; the setting `{w}` is ignored"),
        (false, None) => "not set (the default)".to_string(),
        (false, Some(w)) if w == "poller" => {
            "set to poller, which reads as shadow (there is no poller)".to_string()
        }
        (false, Some(w)) => format!("set to {w}"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::settings::StoredSetting;

    fn settings(v: serde_json::Value) -> Effective {
        Effective::resolve(
            &[StoredSetting {
                key: "delivery.engine_rules".into(),
                value: v,
                updated_at: time::OffsetDateTime::UNIX_EPOCH,
                updated_by: "test".into(),
            }],
            None,
        )
    }

    #[test]
    fn builtins_run_on_the_engine_and_custom_rules_in_shadow() {
        let e = Effective::defaults();
        for rule in BUILTIN_RULES {
            let expected = if rule == "pr_labels" {
                Owner::Shadow
            } else {
                Owner::Engine
            };
            assert_eq!(owner(&e, rule), expected, "{rule}");
        }
        assert!(why(&e, "pr_labels").contains("shadow"));
        assert_eq!(owner(&e, "acme.ping"), Owner::Shadow);
        let e = settings(json!({"ci_note": "poller", "acme.ping": "engine"}));
        assert_eq!(owner(&e, "ci_note"), Owner::Engine);
        assert!(why(&e, "ci_note").contains("ignored"));
        assert_eq!(owner(&e, "acme.ping"), Owner::Engine);
        let e = settings(json!({"acme.ping": "poller"}));
        assert_eq!(owner(&e, "acme.ping"), Owner::Shadow);
        assert!(why(&e, "acme.ping").contains("reads as shadow"));
        let live = [StoredSetting {
            key: "delivery.pr_labels".into(),
            value: json!({"mode": "live", "names": {}}),
            updated_at: time::OffsetDateTime::UNIX_EPOCH,
            updated_by: "test".into(),
        }];
        let e = Effective::resolve(&[], Some(&live));
        assert_eq!(owner(&e, "pr_labels"), Owner::Engine);
        assert!(why(&e, "pr_labels").contains("live"));
    }
}
