//! Which rules the engine performs and which it only records.
//!
//! - **A built-in rule** always runs on the engine: there is no other system to act for it
//!   (the old poller was removed in DE 8/8). A `delivery.engine_rules` entry for a built-in
//!   rule is ignored; the Engine page says so.
//! - **An embedder's rule** is recorded only (`shadow`) unless `delivery.engine_rules` sets
//!   it to `engine`. `poller`, a word from before DE 8/8, reads as `shadow`.

use crate::settings::Effective;

/// The built-in rules.
pub const BUILTIN_RULES: [&str; 14] = [
    "ci_note",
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
];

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
