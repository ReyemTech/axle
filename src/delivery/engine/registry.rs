//! The engine's open seams: the [`Rule`] trait and the ordered [`RuleRegistry`] `decide`
//! runs, and the [`ActionHandler`]s that perform custom action kinds. The built-in rules use
//! the same seam; an embedder (a crate that uses `axle` as a library) adds its own through
//! `AppState::with_engine_rules` and `AppState::with_action_handlers`.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use time::OffsetDateTime;
use uuid::Uuid;

use super::decide::DequeueNote;
use super::decide::{
    Action, AutoComplete, AutoMerge, BlockedCleanNote, CiNote, ConflictNote, Decision,
    DeliveryContext, DeployStage, FindingsNote, PrChecklist, RegistryRule, ReleaseStage,
    ReviewRound, RuleContext, StackOrder, StackRegister, StackRetarget, StageMerged, builtin_kind,
};
use super::labels::PullRequestLabels;
use super::model::{FieldSet, PrSnapshot};
use crate::store::{EngineMark, PrKey};

/// One rule. `decide` is pure: the same inputs give the same decision, and it returns an
/// action or a skip with its reason whenever the rule applies.
pub trait Rule: Send + Sync {
    /// The stored word (`ci_note`, `acme.ping`); unique in a registry.
    fn id(&self) -> &'static str;
    /// The rule in a few words, for the UI (`CI note`).
    fn label(&self) -> &'static str;
    /// Whether an embedder's rule can still act on a merged or closed PR. Built-ins are
    /// selected by the engine's stage and task rules; custom rules opt in explicitly.
    fn acts_on_terminal(&self) -> bool {
        false
    }
    /// The snapshot field groups `decide` reads. While one of them is stale the rule is not
    /// run: it skips and the PR is queued for a read. `ALL` by default, so a rule that does
    /// not say waits for any stale field.
    fn needs(&self) -> FieldSet {
        FieldSet::ALL
    }
    /// Whether this rule can ever apply to the project's configured delivery stages.
    /// Inapplicable rules are not evaluated and do not produce Engine Activity rows.
    fn applies(&self, _delivery: &DeliveryContext) -> bool {
        true
    }
    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext,
        now: OffsetDateTime,
    ) -> Decision;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("a rule with id `{0}` is already registered")]
    DuplicateRule(String),
    #[error("a handler for action kind `{0}` is already registered")]
    DuplicateHandler(String),
    #[error("`{0}` is a built-in action kind")]
    BuiltinKind(String),
}

/// The rules `decide` runs, in registration order, with unique ids.
#[derive(Clone, Default)]
pub struct RuleRegistry {
    rules: Vec<Arc<dyn Rule>>,
}

impl RuleRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// The built-in rules, in the order `decide` runs them.
    pub fn builtin() -> Self {
        let mut r = Self::new();
        let rules: [Arc<dyn Rule>; 17] = [
            Arc::new(CiNote),
            Arc::new(BlockedCleanNote),
            Arc::new(FindingsNote),
            Arc::new(ReviewRound),
            Arc::new(StackRetarget),
            Arc::new(ConflictNote),
            Arc::new(AutoComplete),
            Arc::new(StageMerged),
            Arc::new(ReleaseStage),
            Arc::new(DeployStage),
            Arc::new(DequeueNote),
            Arc::new(AutoMerge),
            Arc::new(StackRegister),
            Arc::new(StackOrder),
            Arc::new(PullRequestLabels),
            Arc::new(PrChecklist),
            Arc::new(RegistryRule),
        ];
        for rule in rules {
            r.register(rule).expect("built-in rule ids are unique");
        }
        r
    }

    /// Adds `rule` after the others; a rule whose id is taken is refused.
    pub fn register(&mut self, rule: Arc<dyn Rule>) -> Result<(), RegistryError> {
        if self.get(rule.id()).is_some() {
            return Err(RegistryError::DuplicateRule(rule.id().to_string()));
        }
        self.rules.push(rule);
        Ok(())
    }

    /// `register`, by value.
    pub fn with(mut self, rule: Arc<dyn Rule>) -> Result<Self, RegistryError> {
        self.register(rule)?;
        Ok(self)
    }

    pub fn rules(&self) -> &[Arc<dyn Rule>] {
        &self.rules
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn Rule>> {
        self.rules.iter().find(|r| r.id() == id)
    }

    pub fn label(&self, id: &str) -> Option<&'static str> {
        self.get(id).map(|r| r.label())
    }

    /// The label of `id`, or `id` itself for a rule this registry does not know. A rule's
    /// sub-comparison (`<rule>:<part>`, such as `auto_complete:reopen`) reads
    /// "<label> (<part>)".
    pub fn label_or_id(&self, id: &str) -> String {
        if let Some(label) = self.label(id) {
            return label.to_string();
        }
        match id.split_once(':') {
            Some((rule, part)) => match self.label(rule) {
                Some(label) => format!("{label} ({part})"),
                None => id.to_string(),
            },
            None => id.to_string(),
        }
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

/// The change request an action is for.
#[derive(Debug, Clone, Copy)]
pub struct ActionTarget<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub task_id: Option<Uuid>,
}

/// What a handler did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandlerOutcome {
    Done,
    Failed { class: String, message: String },
    Skipped { reason: String },
}

/// Performs one custom action kind (`ActionKind::Custom`). In shadow mode the executor only
/// records the action and never calls `execute`; live mode (the cutover) calls it.
#[async_trait]
pub trait ActionHandler: Send + Sync {
    /// The custom kind it performs (`acme.ping`); never a built-in word.
    fn kind(&self) -> &str;
    async fn execute(&self, action: &Action, target: &ActionTarget<'_>) -> HandlerOutcome;
}

/// The registered handlers, by kind.
#[derive(Clone, Default)]
pub struct ActionHandlers {
    by_kind: HashMap<String, Arc<dyn ActionHandler>>,
}

impl ActionHandlers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `handler`; a built-in kind or a kind already handled is refused.
    pub fn register(&mut self, handler: Arc<dyn ActionHandler>) -> Result<(), RegistryError> {
        let kind = handler.kind().to_string();
        if builtin_kind(&kind) {
            return Err(RegistryError::BuiltinKind(kind));
        }
        if self.by_kind.contains_key(&kind) {
            return Err(RegistryError::DuplicateHandler(kind));
        }
        self.by_kind.insert(kind, handler);
        Ok(())
    }

    /// `register`, by value.
    pub fn with(mut self, handler: Arc<dyn ActionHandler>) -> Result<Self, RegistryError> {
        self.register(handler)?;
        Ok(self)
    }

    pub fn get(&self, kind: &str) -> Option<&Arc<dyn ActionHandler>> {
        self.by_kind.get(kind)
    }

    pub fn len(&self) -> usize {
        self.by_kind.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_kind.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::decide::RuleId;

    struct Named(&'static str);

    impl Rule for Named {
        fn id(&self) -> &'static str {
            self.0
        }
        fn label(&self) -> &'static str {
            "Named"
        }
        fn decide(
            &self,
            _: &PrSnapshot,
            _: &[EngineMark],
            _: &RuleContext,
            _: OffsetDateTime,
        ) -> Decision {
            Decision::skip(RuleId(self.0), "never acts")
        }
    }

    struct Kind(&'static str);

    #[async_trait]
    impl ActionHandler for Kind {
        fn kind(&self) -> &str {
            self.0
        }
        async fn execute(&self, _: &Action, _: &ActionTarget<'_>) -> HandlerOutcome {
            HandlerOutcome::Done
        }
    }

    #[test]
    fn registry_rejects_duplicate_id() {
        let mut r = RuleRegistry::builtin();
        assert_eq!(
            r.register(Arc::new(Named("ci_note"))).unwrap_err(),
            RegistryError::DuplicateRule("ci_note".into())
        );
        r.register(Arc::new(Named("acme.x"))).unwrap();
        assert!(r.register(Arc::new(Named("acme.x"))).is_err());
        assert_eq!(r.label_or_id("acme.x"), "Named");
        assert_eq!(r.label_or_id("gone"), "gone");
        assert_eq!(r.label_or_id("acme.x:reopen"), "Named (reopen)");
        assert_eq!(r.label_or_id("gone:reopen"), "gone:reopen");
    }

    #[test]
    fn builtin_registry_order() {
        let ids: Vec<&str> = RuleRegistry::builtin()
            .rules()
            .iter()
            .map(|r| r.id())
            .collect();
        assert_eq!(
            ids,
            [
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
            ]
        );
    }

    #[test]
    fn handlers_reject_builtin_kind() {
        let mut h = ActionHandlers::new();
        assert_eq!(
            h.register(Arc::new(Kind("note_ci_failing"))).unwrap_err(),
            RegistryError::BuiltinKind("note_ci_failing".into())
        );
        h.register(Arc::new(Kind("acme.ping"))).unwrap();
        assert_eq!(
            h.register(Arc::new(Kind("acme.ping"))).unwrap_err(),
            RegistryError::DuplicateHandler("acme.ping".into())
        );
        assert!(h.get("acme.ping").is_some());
    }
}
