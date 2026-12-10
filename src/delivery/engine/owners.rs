//! Which system acts for each delivery rule: the old poller or the engine. Both ask this one
//! lookup, so exactly one of them acts per (project, rule).
//!
//! - **`delivery.engine_rules`** names an owner per rule: `poller`, `shadow` or `engine`.
//! - **A built-in rule** (one the old poller has) is on the poller unless it says `engine`;
//!   `shadow` on a built-in rule is the same as `poller` (the poller acts, the engine records).
//! - **An embedder's rule** (no poller counterpart) is in `shadow` unless it says `engine`.
//! - **The engine must be running** (`AXL_ENGINE_SHADOW` with a GitHub source) for any rule to
//!   be on the engine; otherwise every built-in rule is on the poller.
//! - **The kill switch** `AXL_ENGINE_RULES_FORCE_POLLER=1` puts every built-in rule back on the
//!   poller (and every embedder's rule in shadow), whatever the setting says.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::domain::ProjectId;
use crate::settings::Effective;
use crate::store::{Store, StoreResult};

/// The built-in rules, each with an old-poller counterpart.
pub const BUILTIN_RULES: [&str; 9] = [
    "ci_note",
    "findings_note",
    "review_round",
    "stack_retarget",
    "conflict_note",
    "auto_complete",
    "stage_merged",
    "release_stage",
    "deploy_stage",
];

/// Whether the old poller has `rule`.
pub fn has_poller(rule: &str) -> bool {
    BUILTIN_RULES.contains(&rule)
}

/// Who acts for a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Owner {
    /// The old poller acts; the engine records what it would do.
    Poller,
    /// Nobody acts; the engine records what it would do (a rule the poller does not have).
    Shadow,
    /// The engine acts; the poller skips the rule's action.
    Engine,
}

impl Owner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poller => "poller",
            Self::Shadow => "shadow",
            Self::Engine => "engine",
        }
    }

    /// The owner in words, for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Poller => "Poller acts, engine records",
            Self::Shadow => "Engine records only",
            Self::Engine => "Engine acts, poller skips",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        match word {
            "poller" => Some(Self::Poller),
            "shadow" => Some(Self::Shadow),
            "engine" => Some(Self::Engine),
            _ => None,
        }
    }
}

/// The process-wide part of the lookup: the kill switch and whether the engine runs.
#[derive(Debug, Default)]
pub struct Cutover {
    force_poller: bool,
    engine_running: AtomicBool,
}

impl Cutover {
    pub fn new(force_poller: bool) -> Self {
        Self {
            force_poller,
            engine_running: AtomicBool::new(false),
        }
    }

    /// Set by the engine when it starts (and cleared if it stops).
    pub fn set_engine_running(&self, running: bool) {
        self.engine_running.store(running, Ordering::SeqCst);
    }

    pub fn engine_running(&self) -> bool {
        self.engine_running.load(Ordering::SeqCst)
    }

    pub fn force_poller(&self) -> bool {
        self.force_poller
    }

    /// The owner word `e` sets for `rule`, if any.
    pub fn configured(e: &Effective, rule: &str) -> Option<Owner> {
        e.engine_rules().get(rule).and_then(|w| Owner::parse(w))
    }

    /// Who acts for `rule` under the settings `e` (see the module comment).
    pub fn owner(&self, e: &Effective, rule: &str) -> Owner {
        self.resolve(Self::configured(e, rule), has_poller(rule))
    }

    fn resolve(&self, configured: Option<Owner>, poller: bool) -> Owner {
        let fallback = if poller { Owner::Poller } else { Owner::Shadow };
        if self.force_poller || !self.engine_running() {
            return fallback;
        }
        match configured {
            Some(Owner::Engine) => Owner::Engine,
            _ => fallback,
        }
    }

    /// Why `rule` has the owner it has, in words, for the UI.
    pub fn why(&self, e: &Effective, rule: &str) -> String {
        let configured = Self::configured(e, rule);
        let set = configured.map_or_else(
            || "not set (the default)".to_string(),
            |o| format!("set to {}", o.as_str()),
        );
        if self.force_poller {
            return format!("{set}; AXL_ENGINE_RULES_FORCE_POLLER is on");
        }
        if !self.engine_running() {
            return format!("{set}; the engine is not running (AXL_ENGINE_SHADOW)");
        }
        match (configured, has_poller(rule)) {
            (Some(Owner::Shadow), true) => {
                format!("{set}; a built-in rule in shadow stays on the poller")
            }
            (Some(Owner::Poller), false) => format!("{set}; the poller has no such rule"),
            _ => set,
        }
    }

    /// `owner` for `rule` in `project`, reading its settings.
    pub async fn owner_for(
        &self,
        store: &dyn Store,
        project: ProjectId,
        rule: &str,
    ) -> StoreResult<Owner> {
        if self.force_poller || !self.engine_running() {
            return Ok(self.resolve(None, has_poller(rule)));
        }
        let e = crate::service::settings::effective(store, Some(project)).await?;
        Ok(self.owner(&e, rule))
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

    fn running(force: bool) -> Cutover {
        let c = Cutover::new(force);
        c.set_engine_running(true);
        c
    }

    #[test]
    fn owner_defaults_poller_for_builtins_and_shadow_for_custom() {
        let c = running(false);
        let e = Effective::defaults();
        for rule in BUILTIN_RULES {
            assert_eq!(c.owner(&e, rule), Owner::Poller, "{rule}");
        }
        assert_eq!(c.owner(&e, "acme.ping"), Owner::Shadow);
        let e = settings(json!({"ci_note": "engine", "acme.ping": "engine"}));
        assert_eq!(c.owner(&e, "ci_note"), Owner::Engine);
        assert_eq!(c.owner(&e, "review_round"), Owner::Poller);
        assert_eq!(c.owner(&e, "acme.ping"), Owner::Engine);
        // Back to the poller.
        let e = settings(json!({"ci_note": "poller"}));
        assert_eq!(c.owner(&e, "ci_note"), Owner::Poller);
    }

    #[test]
    fn shadow_on_builtin_is_poller() {
        let c = running(false);
        let e = settings(json!({"ci_note": "shadow", "acme.ping": "poller"}));
        assert_eq!(c.owner(&e, "ci_note"), Owner::Poller);
        assert_eq!(c.owner(&e, "acme.ping"), Owner::Shadow);
        assert!(c.why(&e, "ci_note").contains("stays on the poller"));
    }

    #[test]
    fn engine_needs_a_running_engine() {
        let c = Cutover::new(false);
        let e = settings(json!({"ci_note": "engine"}));
        assert_eq!(c.owner(&e, "ci_note"), Owner::Poller);
        assert!(c.why(&e, "ci_note").contains("not running"));
        c.set_engine_running(true);
        assert_eq!(c.owner(&e, "ci_note"), Owner::Engine);
    }

    #[test]
    fn kill_switch_forces_poller() {
        let c = running(true);
        let all: serde_json::Map<String, serde_json::Value> = BUILTIN_RULES
            .iter()
            .chain(&["acme.ping"])
            .map(|r| (r.to_string(), json!("engine")))
            .collect();
        let e = settings(serde_json::Value::Object(all));
        for rule in BUILTIN_RULES {
            assert_eq!(c.owner(&e, rule), Owner::Poller, "{rule}");
        }
        assert_eq!(c.owner(&e, "acme.ping"), Owner::Shadow);
        assert!(
            c.why(&e, "ci_note")
                .contains("AXL_ENGINE_RULES_FORCE_POLLER")
        );
    }
}
