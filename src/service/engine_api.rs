//! The delivery engine's capabilities, one service for every caller: the Engine page
//! (`ui::engine`), `/v1/engine/*` (`http::engine`), `axl engine` and an embedder's own
//! routes (`ScopeContext::engine`). It reads the engine's health, its decision log
//! (Activity) and shadow comparisons with keyset cursors, lists and sets each rule's owner
//! (`delivery.engine_rules`), and performs a manual custom action once per idempotency key
//! through the send ledger (`engine_sends`).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::delivery::engine::decide::{Action, ActionKind, RuleId, builtin_kind};
use crate::delivery::engine::execute::SEND_LEASE;
use crate::delivery::engine::owners;
use crate::delivery::engine::registry::{
    ActionHandlers, ActionTarget, HandlerOutcome, RuleRegistry,
};
use crate::delivery::engine::status::EngineRuntime;
use crate::events::{Event, EventBus};
use crate::service::engine_health::{EngineHealth, EngineMode, HealthWindow, RepoNote};
use crate::service::settings::{self, SettingsError};
use crate::settings::SettingScope;
use crate::store::{
    ActionMode, ActionOutcome, DecisionKind, ENGINE_ACTIONS_LIMIT, EngineAction,
    EngineActionFilter, EngineActionWrite, EngineSend, EngineSendClaim, EngineSendFinish, PrKey,
    ReadPath, SendClaim, SendState, ShadowDiff, ShadowDiffFilter, ShadowVerdict, Source, Store,
    StoreError, WorkOrigin,
};

/// The rule a manual action is recorded under (`engine_actions.rule`, `engine_sends.rule`).
pub const MANUAL_RULE: &str = "manual";
/// The send-ledger key prefix of a manual action: `manual:<Idempotency-Key>`.
pub const MANUAL_PREFIX: &str = "manual:";
/// How long a manual action's handler may run: well inside the send's lease (`SEND_LEASE`).
pub const MANUAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// The longest `Idempotency-Key` accepted.
pub const MAX_IDEMPOTENCY_KEY: usize = 200;
/// The setting `PUT /v1/engine/rules/{rule}` writes.
const RULES_KEY: &str = "delivery.engine_rules";
/// How often `set_rule_owner` retries a lost compare-and-swap.
const RULES_CAS_TRIES: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum EngineApiError {
    /// A query or body the API cannot use (400).
    #[error("{0}")]
    BadRequest(&'static str),
    /// A value the setting refused (422).
    #[error("{0}")]
    Invalid(String),
    #[error("{detail}")]
    NotFound { code: &'static str, detail: String },
    #[error("{detail}")]
    Conflict { code: &'static str, detail: String },
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<SettingsError> for EngineApiError {
    fn from(e: SettingsError) -> Self {
        match e {
            SettingsError::Invalid(e) => Self::Invalid(e.to_string()),
            SettingsError::Store(e) => Self::Store(e),
        }
    }
}

type Result<T> = std::result::Result<T, EngineApiError>;

/// One scope's engine capabilities.
#[derive(Clone)]
pub struct EngineApi {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) has_github: bool,
    pub(crate) runtime: EngineRuntime,
    pub(crate) rules: Arc<RuleRegistry>,
    pub(crate) handlers: Arc<ActionHandlers>,
    pub(crate) bus: EventBus,
}

/// `GET /v1/engine/activity` and the Activity tab's filters. Every field is optional; blank
/// reads as absent.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ActivityQuery {
    pub repo: Option<String>,
    pub pr: Option<String>,
    pub rule: Option<String>,
    pub outcome: Option<String>,
    pub credential: Option<String>,
    pub source: Option<String>,
    /// A task id (UUID).
    pub task: Option<String>,
    #[serde(default)]
    pub include_terminal_skips: bool,
    /// `next_cursor` of the page before.
    pub cursor: Option<String>,
    /// Rows per page; `ENGINE_ACTIONS_LIMIT` when absent, at most `ENGINE_LIST_MAX`.
    pub limit: Option<u32>,
}

/// One page of the decision log.
#[derive(Debug, Clone)]
pub struct ActivityPage {
    /// The filter the page was read with (normalised: the repo lowercased, the PR a number).
    pub filter: EngineActionFilter,
    pub rows: Vec<EngineAction>,
    /// The cursor of the next page; `None` on the last.
    pub next_cursor: Option<String>,
}

/// `GET /v1/engine/shadow`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ShadowQuery {
    pub rule: Option<String>,
    pub repo: Option<String>,
    pub verdict: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct ShadowPage {
    pub rows: Vec<ShadowDiff>,
    pub next_cursor: Option<String>,
}

/// One rule and who acts for it under the settings asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleView {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub settings: &'static [&'static str],
    pub configuration: &'static str,
    pub builtin: bool,
    /// `engine` or `shadow`.
    pub owner: &'static str,
    pub owner_label: &'static str,
    pub why: String,
}

/// A manual action (`POST /v1/engine/actions`): a custom kind an embedder's
/// `ActionHandler` performs, on one PR at one head.
#[derive(Debug, Clone, Deserialize)]
pub struct ManualAction {
    pub kind: String,
    /// `owner/name` on github.com.
    pub repo: String,
    pub pr: i64,
    pub head_sha: String,
    #[serde(default = "empty_object")]
    pub params: Value,
}

fn empty_object() -> Value {
    json!({})
}

/// What a manual action did; a repeat with the same key returns the first result with
/// `replayed: true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManualResult {
    pub idempotency_key: String,
    pub kind: String,
    /// `done`, `failed` or `skipped`; `lost` when an attempt never finished (the server
    /// stopped while performing it).
    pub outcome: String,
    pub reason: String,
    pub error_class: Option<String>,
    /// The `engine_actions` row; `None` when the attempt never recorded one.
    pub action_id: Option<Uuid>,
    pub replayed: bool,
}

fn given(v: &Option<String>) -> Option<String> {
    v.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The Activity source filter's words: each origin, then each read path.
pub fn source_words() -> Vec<&'static str> {
    WorkOrigin::ALL
        .iter()
        .map(|o| o.as_str())
        .chain(ReadPath::ALL.iter().map(|r| r.as_str()))
        .collect()
}

/// A keyset cursor as the API hands it out: `<unix nanos>_<id>`.
pub fn encode_cursor(at: OffsetDateTime, id: Uuid) -> String {
    format!("{}_{id}", at.unix_timestamp_nanos())
}

pub fn decode_cursor(s: &str) -> Option<(OffsetDateTime, Uuid)> {
    let (nanos, id) = s.split_once('_')?;
    let at = OffsetDateTime::from_unix_timestamp_nanos(nanos.parse().ok()?).ok()?;
    Some((at, Uuid::parse_str(id).ok()?))
}

fn cursor_of(q: &Option<String>) -> Result<Option<(OffsetDateTime, Uuid)>> {
    match given(q) {
        None => Ok(None),
        Some(c) => decode_cursor(&c)
            .map(Some)
            .ok_or(EngineApiError::BadRequest("Unreadable cursor.")),
    }
}

/// `v` with every object's members in key order, so two equal bodies hash alike.
fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), canonical(&o[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn body_digest(a: &ManualAction) -> String {
    let body = canonical(&json!({
        "kind": a.kind, "repo": a.repo, "pr": a.pr, "head_sha": a.head_sha, "params": a.params,
    }));
    Sha256::digest(body.to_string().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn idempotency_key_ok(k: &str) -> bool {
    !k.is_empty() && k.len() <= MAX_IDEMPOTENCY_KEY && k.bytes().all(|b| b.is_ascii_graphic())
}

impl EngineApi {
    /// The engine's health over `window`, as the Health tab shows it.
    pub async fn health(&self, window: HealthWindow) -> EngineHealth {
        crate::service::engine_health::health(
            &*self.store,
            &self.config,
            self.has_github,
            &self.runtime,
            window,
            self.clock.now(),
        )
        .await
    }

    /// The rule registry: every rule the engine runs, built-in first.
    pub fn registry(&self) -> &Arc<RuleRegistry> {
        &self.rules
    }

    /// One page of the decision log, newest first.
    pub async fn activity(&self, q: &ActivityQuery) -> Result<ActivityPage> {
        let number = match given(&q.pr) {
            Some(pr) => Some(
                pr.trim_start_matches('#')
                    .parse::<i64>()
                    .map_err(|_| EngineApiError::BadRequest("PR must be a number."))?,
            ),
            None => None,
        };
        let outcome = match given(&q.outcome) {
            Some(o) => Some(o.parse::<ActionOutcome>().map_err(|_| {
                EngineApiError::BadRequest("Outcome must be pending, done, failed or skipped.")
            })?),
            None => None,
        };
        let source = given(&q.source);
        if source
            .as_deref()
            .is_some_and(|w| !source_words().contains(&w))
        {
            return Err(EngineApiError::BadRequest("Unknown source."));
        }
        let rule = given(&q.rule);
        if rule
            .as_deref()
            .is_some_and(|r| r != MANUAL_RULE && self.rules.get(r).is_none())
        {
            return Err(EngineApiError::BadRequest("Unknown rule."));
        }
        let task_id = match given(&q.task) {
            Some(t) => Some(
                Uuid::parse_str(&t)
                    .map_err(|_| EngineApiError::BadRequest("Task must be a task id."))?,
            ),
            None => None,
        };
        let filter = EngineActionFilter {
            repo_path: given(&q.repo).map(|r| r.to_ascii_lowercase()),
            number,
            rule,
            outcome,
            credential: given(&q.credential),
            source,
            task_id,
            include_terminal_skips: q.include_terminal_skips,
            before: cursor_of(&q.cursor)?,
            limit: q.limit.filter(|n| *n > 0).unwrap_or(ENGINE_ACTIONS_LIMIT),
            ..EngineActionFilter::default()
        };
        let rows = self.store.list_engine_actions(&filter).await?;
        let next_cursor = (rows.len() as i64 >= filter.row_limit())
            .then(|| rows.last().map(|r| encode_cursor(r.first_seen_at, r.id)))
            .flatten();
        Ok(ActivityPage {
            filter,
            rows,
            next_cursor,
        })
    }

    /// One page of shadow comparisons, newest first by when each was first written (a rule
    /// pass rewrites them, so the newest comparison would move between pages).
    pub async fn shadow(&self, q: &ShadowQuery) -> Result<ShadowPage> {
        let verdict = match given(&q.verdict) {
            Some(v) => Some(v.parse::<ShadowVerdict>().map_err(|_| {
                EngineApiError::BadRequest(
                    "Verdict must be match, engine_only, old_only or mismatch.",
                )
            })?),
            None => None,
        };
        let filter = ShadowDiffFilter {
            verdict,
            repo_path: given(&q.repo).map(|r| r.to_ascii_lowercase()),
            rule: given(&q.rule),
            by_first_seen: true,
            before: cursor_of(&q.cursor)?,
            limit: q.limit.filter(|n| *n > 0).unwrap_or(ENGINE_ACTIONS_LIMIT),
        };
        let rows = self.store.list_shadow_diffs(&filter).await?;
        let next_cursor = (rows.len() as i64 >= filter.row_limit())
            .then(|| rows.last().map(|r| encode_cursor(r.first_seen_at, r.id)))
            .flatten();
        Ok(ShadowPage { rows, next_cursor })
    }

    /// The project `key`, or `None` for none given.
    async fn project(&self, key: Option<&str>) -> Result<Option<crate::domain::Project>> {
        match key.map(str::trim).filter(|k| !k.is_empty()) {
            None => Ok(None),
            Some(k) => self
                .store
                .get_project_by_key(k)
                .await?
                .map(Some)
                .ok_or_else(|| EngineApiError::NotFound {
                    code: "unknown_project",
                    detail: format!("no project {k:?}"),
                }),
        }
    }

    /// Every rule and its owner under the owner's defaults, or under `project`'s settings.
    pub async fn rules(&self, project: Option<&str>) -> Result<Vec<RuleView>> {
        let project = self.project(project).await?;
        let e = settings::effective(&*self.store, project.map(|p| p.id)).await?;
        Ok(self.rule_views(&e))
    }

    /// `rule_views` over settings already read.
    pub fn rule_views(&self, e: &crate::settings::Effective) -> Vec<RuleView> {
        self.rules
            .rules()
            .iter()
            .map(|r| {
                let o = owners::owner(e, r.id());
                let (description, settings, configuration) = owners::metadata(r.id());
                RuleView {
                    id: r.id(),
                    label: r.label(),
                    description,
                    settings,
                    configuration,
                    builtin: owners::builtin(r.id()),
                    owner: o.as_str(),
                    owner_label: o.label(),
                    why: owners::why(e, r.id()),
                }
            })
            .collect()
    }

    /// Sets who acts for `rule` (`engine` or `shadow`) in the owner's defaults, or in
    /// `project`'s own `delivery.engine_rules`. A built-in rule always runs on the engine:
    /// refused (`builtin_rule`). Returns whether the setting changed; a change is recorded
    /// in the setting history and published.
    pub async fn set_rule_owner(
        &self,
        rule: &str,
        owner: &str,
        project: Option<&str>,
    ) -> Result<bool> {
        if self.rules.get(rule).is_none() {
            return Err(EngineApiError::NotFound {
                code: "unknown_rule",
                detail: format!("the engine runs no rule {rule:?}"),
            });
        }
        if owners::builtin(rule) {
            return Err(EngineApiError::Conflict {
                code: "builtin_rule",
                detail: format!("{rule} is built in: it always runs on the engine"),
            });
        }
        if !matches!(owner, "engine" | "shadow") {
            return Err(EngineApiError::BadRequest(
                "Owner must be engine or shadow.",
            ));
        }
        let project = self.project(project).await?;
        let scope = match &project {
            Some(p) => SettingScope::Project(p.id),
            None => SettingScope::User,
        };
        let own = |scope| async move {
            Ok::<_, StoreError>(
                self.store
                    .list_settings(scope)
                    .await?
                    .into_iter()
                    .find(|r| r.key == RULES_KEY)
                    .map(|r| r.value),
            )
        };
        // A compare-and-swap on the scope's own value, so two owners setting different
        // rules at once both land; a lost race reads again.
        let mut changed = None;
        for _ in 0..RULES_CAS_TRIES {
            let current = own(scope).await?;
            // A project's value replaces the defaults' as a whole: its first one starts from
            // the defaults, so the rules they set keep their owner there.
            let base = match (&current, scope) {
                (None, SettingScope::Project(_)) => own(SettingScope::User).await?,
                _ => current.clone(),
            };
            let mut value = base.filter(Value::is_object).unwrap_or_else(|| json!({}));
            value[rule] = Value::String(owner.to_string());
            changed = settings::set_if(
                &*self.store,
                self.clock.now(),
                scope,
                RULES_KEY,
                current.as_ref(),
                &value,
            )
            .await?;
            if changed.is_some() {
                break;
            }
        }
        let Some(changed) = changed else {
            return Err(EngineApiError::Conflict {
                code: "busy",
                detail: "delivery.engine_rules kept changing; try again".into(),
            });
        };
        if changed {
            self.bus
                .emit(Event::settings_changed(scope, RULES_KEY))
                .await;
        }
        Ok(changed)
    }

    /// Performs `action` once for `key` (the caller's `Idempotency-Key`), recorded for
    /// `subject`. The send ledger holds `manual:<key>`: a repeat with the same body returns
    /// the first result; a different body, or one while the first is still running, is a
    /// conflict. Only custom kinds with a registered handler can be performed by hand: a
    /// built-in kind needs the rule's snapshot and task, so the engine alone performs it.
    pub async fn act(
        &self,
        key: &str,
        action: ManualAction,
        subject: &str,
    ) -> Result<ManualResult> {
        if !idempotency_key_ok(key) {
            return Err(EngineApiError::BadRequest(
                "Send an Idempotency-Key of 1 to 200 visible ASCII characters.",
            ));
        }
        let mut action = action;
        action.repo = action.repo.trim().to_ascii_lowercase();
        action.head_sha = action.head_sha.trim().to_string();
        if !action.repo.contains('/') || action.pr <= 0 || action.head_sha.is_empty() {
            return Err(EngineApiError::BadRequest(
                "Name the PR: repo (owner/name), pr (a number) and head_sha.",
            ));
        }
        if builtin_kind(&action.kind) {
            return Err(EngineApiError::Conflict {
                code: "builtin_kind",
                detail: format!("{} is performed by the engine's rules only", action.kind),
            });
        }
        let Some(handler) = self.handlers.get(&action.kind).cloned() else {
            return Err(EngineApiError::NotFound {
                code: "unknown_kind",
                detail: format!("no handler performs {:?}", action.kind),
            });
        };
        let send_key = format!("{MANUAL_PREFIX}{key}");
        let digest = body_digest(&action);
        let pr = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: action.repo.clone(),
            number: action.pr,
        };
        let claim = self
            .store
            .claim_engine_send(&EngineSendClaim {
                key: &pr,
                head_sha: &action.head_sha,
                rule: &send_rule(&digest),
                action_kind: &action.kind,
                task_id: None,
                send_key: &send_key,
                lease: SEND_LEASE,
                // One attempt: a repeat replays the first result, never retries it.
                max_attempts: 1,
                now: self.clock.now(),
            })
            .await?;
        let (attempt, lease_token) = match claim {
            SendClaim::Claimed {
                attempt,
                lease_token,
                ..
            } => (attempt, lease_token),
            SendClaim::Busy(send) => {
                return Err(if same_send(&send, &action, &digest) {
                    EngineApiError::Conflict {
                        code: "in_progress",
                        detail: "the first request with this Idempotency-Key is still running"
                            .into(),
                    }
                } else {
                    reused()
                });
            }
            SendClaim::Finished(send) | SendClaim::Waiting(send) | SendClaim::GaveUp(send) => {
                return self.replay(key, &send_key, &digest, &send, &action).await;
            }
        };
        let reason = format!("manual action by {subject}");
        let manual = Action {
            rule: RuleId(MANUAL_RULE),
            kind: ActionKind::Custom {
                kind: action.kind.clone(),
                payload: action.params.clone(),
            },
            idempotency_key: send_key.clone(),
            reason: reason.clone(),
        };
        let target = ActionTarget {
            key: &pr,
            head_sha: &action.head_sha,
            task_id: None,
        };
        let run = handler.execute(&manual, &target);
        // The handler must end inside the claim's lease: a repeat after the lease ran out
        // would report the send as lost while it still ran.
        let performed = tokio::time::timeout(MANUAL_TIMEOUT, run)
            .await
            .unwrap_or_else(|_| HandlerOutcome::Failed {
                class: "timeout".into(),
                message: format!(
                    "the handler did not finish within {}s; whether it acted is unknown",
                    MANUAL_TIMEOUT.as_secs()
                ),
            });
        let (state, outcome, error_class, text) = match performed {
            HandlerOutcome::Done => (SendState::Sent, ActionOutcome::Done, None, reason),
            HandlerOutcome::Skipped { reason } => {
                (SendState::Skipped, ActionOutcome::Skipped, None, reason)
            }
            HandlerOutcome::Failed { class, message } => (
                SendState::Failed,
                ActionOutcome::Failed,
                Some(class),
                message,
            ),
        };
        let now = self.clock.now();
        // The log row first: a ledger row finished without one would lose the audit
        // trail, while a log row whose ledger stayed `sending` replays from the log.
        let source = Source::new(WorkOrigin::Manual, Some(subject.to_string()));
        let row = self
            .store
            .record_engine_action(&EngineActionWrite {
                key: &pr,
                head_sha: &action.head_sha,
                rule: MANUAL_RULE,
                task_id: None,
                decision: DecisionKind::Action,
                action_kind: Some(&action.kind),
                idempotency_key: Some(&send_key),
                reason: &text,
                mode: ActionMode::Live,
                outcome,
                error_class: error_class.as_deref(),
                credential: None,
                detail: &json!({
                    "params": action.params,
                    "subject": subject,
                    "body_sha256": digest,
                }),
                source: Some(&source),
                now,
            })
            .await?;
        self.store
            .finish_engine_send(&EngineSendFinish {
                send_key: &send_key,
                attempt,
                lease_token,
                state,
                error_class: error_class.as_deref(),
                reason: &text,
                next_attempt_at: None,
                refund: false,
                now,
            })
            .await?;
        Ok(ManualResult {
            idempotency_key: key.to_string(),
            kind: action.kind,
            outcome: outcome.as_str().to_string(),
            reason: text,
            error_class,
            action_id: Some(row.id),
            replayed: false,
        })
    }

    /// The first result of `send_key`, when `action` is the body that made it.
    async fn replay(
        &self,
        key: &str,
        send_key: &str,
        digest: &str,
        send: &EngineSend,
        action: &ManualAction,
    ) -> Result<ManualResult> {
        let row = self
            .store
            .list_engine_actions(&EngineActionFilter {
                rule: Some(MANUAL_RULE.into()),
                idempotency_key: Some(send_key.into()),
                include_terminal_skips: true,
                limit: 1,
                ..EngineActionFilter::default()
            })
            .await?
            .into_iter()
            .next();
        match row {
            Some(row) => {
                if row.detail.get("body_sha256").and_then(Value::as_str) != Some(digest) {
                    return Err(reused());
                }
                Ok(ManualResult {
                    idempotency_key: key.to_string(),
                    kind: row.action_kind.unwrap_or_default(),
                    outcome: row.outcome.as_str().to_string(),
                    reason: row.reason,
                    error_class: row.error_class,
                    action_id: Some(row.id),
                    replayed: true,
                })
            }
            // Finished in the ledger but never recorded (the server stopped in between):
            // the ledger's own fields are all there is to compare and report.
            None => {
                if !same_send(send, action, digest) {
                    return Err(reused());
                }
                let outcome = match send.state {
                    SendState::Sent => "done",
                    SendState::Skipped => "skipped",
                    SendState::Failed => "failed",
                    SendState::Sending => "lost",
                };
                Ok(ManualResult {
                    idempotency_key: key.to_string(),
                    kind: send.action_kind.clone(),
                    outcome: outcome.into(),
                    reason: send.reason.clone(),
                    error_class: send.error_class.clone(),
                    action_id: None,
                    replayed: true,
                })
            }
        }
    }
}

/// The ledger row's `rule` for a manual send: `manual@<body digest>`, so the claim itself
/// records which body made it, before any log row exists (and after one is pruned).
fn send_rule(digest: &str) -> String {
    format!("{MANUAL_RULE}@{digest}")
}

fn same_send(send: &EngineSend, a: &ManualAction, digest: &str) -> bool {
    send.rule == send_rule(digest)
        && send.action_kind == a.kind
        && send.key.repo_path == a.repo
        && send.key.number == a.pr
        && send.head_sha == a.head_sha
}

fn reused() -> EngineApiError {
    EngineApiError::Conflict {
        code: "idempotency_key_reused",
        detail: "this Idempotency-Key was used with a different body".into(),
    }
}

// ---------------------------------------------------------------- JSON

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_else(|_| t.to_string())
}

fn pr_json(k: &PrKey) -> Value {
    json!({ "forge": k.forge, "host": k.host, "repo": k.repo_path, "number": k.number })
}

/// A decision-log row as `/v1/engine/activity` returns it.
pub fn action_json(a: &EngineAction) -> Value {
    json!({
        "id": a.id,
        "pr": pr_json(&a.key),
        "head_sha": a.head_sha,
        "rule": a.rule,
        "task_id": a.task_id,
        "decision": a.decision.as_str(),
        "action_kind": a.action_kind,
        "idempotency_key": a.idempotency_key,
        "reason": a.reason,
        "mode": a.mode.as_str(),
        "outcome": a.outcome.as_str(),
        "error_class": a.error_class,
        "credential": a.credential,
        "detail": a.detail,
        "first_seen_at": rfc3339(a.first_seen_at),
        "last_seen_at": rfc3339(a.last_seen_at),
        "seen_count": a.seen_count,
        "finished_at": a.finished_at.map(rfc3339),
        "source": a.source.as_ref().map(Source::to_json),
    })
}

/// A shadow comparison as `/v1/engine/shadow` returns it.
pub fn diff_json(d: &ShadowDiff) -> Value {
    json!({
        "id": d.id,
        "pr": pr_json(&d.key),
        "head_sha": d.head_sha,
        "rule": d.rule,
        "task_id": d.task_id,
        "verdict": d.verdict.as_str(),
        "engine_decision": d.engine_decision.as_str(),
        "engine_reason": d.engine_reason,
        "old_reason": d.old_reason,
        "engine_kind": d.engine_kind,
        "old_kind": d.old_kind,
        "engine_action_id": d.engine_action_id,
        "decided_at": d.decided_at.map(rfc3339),
        "first_seen_at": rfc3339(d.first_seen_at),
        "last_seen_at": rfc3339(d.last_seen_at),
        "seen_count": d.seen_count,
    })
}

fn section<T>(s: &std::result::Result<T, &'static str>, f: impl FnOnce(&T) -> Value) -> Value {
    match s {
        Ok(v) => f(v),
        Err(why) => json!({ "error": why }),
    }
}

/// The Health tab's figures as `/v1/engine/health` returns them. A section that did not
/// read is `{"error": "<why>"}`.
pub fn health_json(h: &EngineHealth) -> Value {
    let pass = |p: &crate::store::EnginePass| json!({ "last_pass": rfc3339(p.at), "host": p.host, "role": p.role });
    let mut mode = match &h.mode {
        EngineMode::Off => json!({
            "state": "off",
            "reason": "this process has no GitHub credential; no engine pass recorded",
        }),
        EngineMode::Running(p) => json!({ "state": "running", "pass": pass(p) }),
        EngineMode::Stale(p) => json!({
            "state": "not_running",
            "reason": "no engine pass within 3 reconcile intervals",
            "pass": pass(p),
        }),
        EngineMode::NoPass => json!({
            "state": "not_running", "reason": "no engine pass recorded yet",
        }),
        EngineMode::Unknown => json!({
            "state": "unknown", "reason": "could not read the last engine pass",
        }),
    };
    mode["this_process"] = json!(h.role);
    json!({
        "now": rfc3339(h.now),
        "mode": mode,
        "window": h.window.as_str(),
        "retention_days": h.retention_days,
        "reconcile": {
            "configured_secs": h.reconcile.configured.as_secs(),
            "effective_secs": h.reconcile.effective.as_secs(),
            "webhooks_healthy": h.reconcile.webhooks_healthy,
            "last_webhook": h.reconcile.last_webhook.map(rfc3339),
        },
        "runtime": h.runtime.as_ref().map(|rt| json!({
            "started_at": rfc3339(rt.started_at),
            "host": rt.host,
            "last_reconcile": rt.last_reconcile.map(|m| json!({
                "at": rfc3339(m.at), "repos": m.repos,
            })),
            "next_reconcile": rt.next_reconcile.map(rfc3339),
            "budgets": rt.budgets.iter().map(|b| json!({
                "credential": b.credential,
                "backoff": b.backoff.map(|(class, until)| json!({
                    "class": class, "until": rfc3339(until),
                })),
            })).collect::<Vec<_>>(),
        })),
        "queue": section(&h.queue, |q| json!({
            "counts": {
                "queued": q.counts.queued,
                "leased": q.counts.leased,
                "retrying": q.counts.retrying,
                "lease_expired": q.counts.lease_expired,
            },
            "capped": q.capped,
            "rows": q.rows.iter().map(|r| json!({
                "target": r.target,
                "reason": r.reason.as_str(),
                "origin": r.origin.as_str(),
                "origin_detail": r.origin_detail,
                "state": r.state.label(),
                "attempts": r.attempts,
                "not_before": rfc3339(r.not_before),
                "lease_until": r.lease_until.map(rfc3339),
                "error_class": r.error_class,
                "error": r.error,
            })).collect::<Vec<_>>(),
        })),
        "repos": section(&h.repos, |rows| Value::Array(rows.iter().map(|r| json!({
            "repo": r.repo,
            "snapshots_open": r.snapshots_open,
            "snapshots_total": r.snapshots_total,
            "note": match &r.note {
                RepoNote::None => Value::Null,
                RepoNote::Never => json!("never_observed"),
                RepoNote::Truncated => json!("truncated"),
                RepoNote::Failed(class) => json!({ "failed": class }),
                RepoNote::NoLongerRead => json!("no_longer_read"),
            },
            "last": r.last.as_ref().map(|o| json!({
                "finished_at": rfc3339(o.finished_at),
                "duration_ms": o.duration_ms,
                "outcome": o.outcome.as_str(),
                "error_class": o.error_class,
                "prs_read": o.prs_read,
                "written": o.written,
                "truncated": o.truncated,
            })),
        })).collect())),
        "failures": section(&h.failures, |f| json!({
            "observes": f.observes,
            "failed": f.failed(),
            "by_class": f.failures.iter().map(|(c, n)| json!({ "class": c, "count": n }))
                .collect::<Vec<_>>(),
            "by_origin": f.by_origin.iter().map(|(o, n)| json!({ "origin": o, "count": n }))
                .collect::<Vec<_>>(),
        })),
        "queue_removals": section(&h.queue_removals, |q| json!({
            "total": q.total,
            "reasons": q.reasons.iter().map(|r| json!({ "reason": r.reason, "count": r.count }))
                .collect::<Vec<_>>(),
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips() {
        let at = OffsetDateTime::from_unix_timestamp_nanos(1_765_000_000_123_456_000).unwrap();
        let id = Uuid::now_v7();
        assert_eq!(decode_cursor(&encode_cursor(at, id)), Some((at, id)));
        assert_eq!(decode_cursor("nope"), None);
        assert_eq!(decode_cursor("12_nope"), None);
    }

    #[test]
    fn digest_ignores_key_order() {
        let a = |params| ManualAction {
            kind: "acme.ping".into(),
            repo: "acme/web".into(),
            pr: 7,
            head_sha: "abc".into(),
            params,
        };
        assert_eq!(
            body_digest(&a(json!({"a": 1, "b": {"y": 2, "x": 1}}))),
            body_digest(&a(json!({"b": {"x": 1, "y": 2}, "a": 1})))
        );
        assert_ne!(
            body_digest(&a(json!({"a": 1}))),
            body_digest(&a(json!({"a": 2})))
        );
    }
}
