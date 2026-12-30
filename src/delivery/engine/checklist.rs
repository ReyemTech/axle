//! Performs `axle.pr_checklist` (the `pr_checklist` rule, `decide::pr_checklist`): reads the
//! PR's full body, rewrites only its verification section (or appends it once), and records
//! the render in the rule's mark. An unchanged body sends no PATCH; a removed section is
//! never put back.
//!
//! Performs `axle.pr_checklist_item` too ([`PrChecklistItemHandler`]): an extension's tick on
//! an item whose `check` names it, by `POST /v1/engine/actions`.

use std::sync::Arc;

use super::decide::Action;
use super::decide::pr_checklist::{
    BODY_MAX, ExtraItem, ITEM_RULE_PREFIX, RULE, Ticks, append_section, digest, replace_section,
    ticks_after, with_ticks,
};
use super::registry::{ActionHandler, ActionTarget, HandlerOutcome};
use crate::clock::Clock;
use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;
use crate::store::{EngineMarkWrite, NewEngineWork, Store, WorkOrigin, WorkReason};

pub struct PrChecklistHandler {
    client: Arc<GithubClient>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
}

impl PrChecklistHandler {
    pub fn new(client: Arc<GithubClient>, store: Arc<dyn Store>, clock: Arc<dyn Clock>) -> Self {
        Self {
            client,
            store,
            clock,
        }
    }

    async fn mark(
        &self,
        action: &Action,
        target: &ActionTarget<'_>,
        written: &str,
        ticks: &Ticks,
        inserted: bool,
        removed: bool,
    ) -> Result<(), String> {
        let planned = action.kind.detail();
        let detail = serde_json::json!({
            "digest": digest(written),
            "ticks": ticks,
            "ci_green_head": planned["ci_green_head"],
            "seq": planned["seq"],
            "action_key": action.idempotency_key,
            "inserted": inserted,
            "removed": removed,
        });
        let mark = EngineMarkWrite {
            key: target.key,
            head_sha: target.head_sha,
            rule: RULE,
            detail: &detail,
            now: self.clock.now(),
        };
        match self.store.put_engine_mark(&mark).await {
            Ok(true) => Ok(()),
            Ok(false) => self
                .store
                .update_engine_mark(&mark)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[async_trait::async_trait]
impl ActionHandler for PrChecklistHandler {
    fn kind(&self) -> &str {
        super::decide::pr_checklist::KIND
    }

    async fn execute(&self, action: &Action, target: &ActionTarget<'_>) -> HandlerOutcome {
        let Some(repo) = RepoRef::parse(&target.key.repo_path) else {
            return HandlerOutcome::Failed {
                class: "invalid_repo".into(),
                message: "the pull request repository path is invalid".into(),
            };
        };
        let planned = action.kind.detail();
        let Some(section) = planned.get("section").and_then(|v| v.as_str()) else {
            return HandlerOutcome::Failed {
                class: "invalid_checklist".into(),
                message: "the engine's planned checklist could not be read".into(),
            };
        };
        let was_inserted = planned.get("inserted").and_then(|v| v.as_bool()) == Some(true);
        let failed = |e: &crate::delivery::github::client::GhError| HandlerOutcome::Failed {
            class: super::perform::gh_class(e),
            message: e.to_string(),
        };
        let body = match self.client.pr_body(&repo, target.key.number).await {
            Ok(body) => body.unwrap_or_default().replace("\r\n", "\n"),
            Err(e) => return failed(&e),
        };
        // Ticks people made on the PR's extra items are kept: read them from the body, so a
        // re-render never unticks them (`reset_on_push` items untick on a new head).
        // An extension item's tick is the render's (its mark), never a person's.
        let items: Vec<ExtraItem> = planned
            .get("items")
            .and_then(|v| serde_json::from_value::<Vec<ExtraItem>>(v.clone()).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i.check.is_none())
            .collect();
        let previous: Ticks = planned
            .get("ticks")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let rendered = planned.get("rendered_head").and_then(|v| v.as_str());
        let ticks = ticks_after(&items, &body, &previous, rendered, target.head_sha);
        let section = with_ticks(section, &items, &ticks, target.head_sha);
        let section = section.as_str();
        // `present`: the body has (or had, once removed) a section of Axle's.
        let (next, present, removed) = match replace_section(&body, section) {
            Some(next) => (next, true, false),
            None if was_inserted => (body.clone(), true, true),
            None => (append_section(&body, section), false, false),
        };
        let mut inserted = present;
        let outcome = if removed {
            HandlerOutcome::Skipped {
                reason: "the verification section was removed from the PR body; Axle does not \
                         put it back"
                    .into(),
            }
        } else if next == body {
            HandlerOutcome::Skipped {
                reason: "the verification section is already current".into(),
            }
        } else if next.chars().count() > BODY_MAX {
            // No mark: the render is not current, so a later pass (a shorter body) retries.
            return HandlerOutcome::Failed {
                class: "body_too_long".into(),
                message: format!("the PR body would be over {BODY_MAX} characters"),
            };
        } else {
            match self
                .client
                .set_pr_body(&repo, target.key.number, &next)
                .await
            {
                Ok(()) => {
                    inserted = true;
                    HandlerOutcome::Done
                }
                Err(e) => return failed(&e),
            }
        };
        if let Err(message) = self
            .mark(action, target, section, &ticks, inserted, removed)
            .await
        {
            return HandlerOutcome::Failed {
                class: "store".into(),
                message,
            };
        }
        outcome
    }
}

/// The kind an extension posts to tick (or untick) an extra item at a head.
pub const ITEM_KIND: &str = "axle.pr_checklist_item";

/// Performs [`ITEM_KIND`] `{item, extension, ticked?}` (`ticked` defaults to true): records
/// the tick in the `pr_checklist_item:<item>` mark at the action's head and queues the PR,
/// so the checklist renders it. The render ticks the item only when its `check` names this
/// extension. shortcut: any Human-role caller may tick any item under any extension name;
/// bind extension names to callers if extensions get their own principals.
pub struct PrChecklistItemHandler {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    bus: crate::events::EventBus,
}

impl PrChecklistItemHandler {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, bus: crate::events::EventBus) -> Self {
        Self { store, clock, bus }
    }
}

fn item_id_ok(id: &str) -> bool {
    (1..=60).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn extension_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// Whether a project whose task the rule pass decides this PR for (in flight, or settled
/// within `SETTLED_FOLLOW`) configures `item` with `check = "extension:<extension>"` in its
/// effective `delivery.pr_checklist_items`, the settings the rule renders from.
async fn configured(
    store: &dyn Store,
    key: &crate::store::PrKey,
    item: &str,
    extension: &str,
    now: time::OffsetDateTime,
) -> crate::store::StoreResult<bool> {
    let mut rows = store.delivery_in_flight().await?;
    rows.extend(
        store
            .delivery_settled(now - super::compare::SETTLED_FOLLOW)
            .await?,
    );
    let check = format!("extension:{extension}");
    let mut seen = Vec::new();
    for f in rows.iter().filter(|f| {
        f.pr.number == Some(key.number) && f.pr.repo.eq_ignore_ascii_case(&key.repo_path)
    }) {
        if seen.contains(&f.task.project_id) {
            continue;
        }
        seen.push(f.task.project_id);
        let settings =
            crate::service::settings::effective_with_presets(store, Some(f.task.project_id))
                .await?;
        let items: Vec<ExtraItem> =
            serde_json::from_value(settings.pr_checklist_items()).unwrap_or_default();
        if items
            .iter()
            .any(|i| i.id == item && i.check.as_deref() == Some(check.as_str()))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[async_trait::async_trait]
impl ActionHandler for PrChecklistItemHandler {
    fn kind(&self) -> &str {
        ITEM_KIND
    }

    async fn execute(&self, action: &Action, target: &ActionTarget<'_>) -> HandlerOutcome {
        let params = action.kind.detail();
        let text = |field: &str| params.get(field).and_then(|v| v.as_str());
        let (Some(item), Some(extension)) = (
            text("item").filter(|i| item_id_ok(i)),
            text("extension").filter(|e| extension_name_ok(e)),
        ) else {
            return HandlerOutcome::Failed {
                class: "invalid_params".into(),
                message: "send params {\"item\": an item id, \"extension\": a name of lowercase \
                          letters, digits, ., _ and -, \"ticked\": true or false}"
                    .into(),
            };
        };
        let ticked = match params.get("ticked") {
            None => true,
            Some(t) => match t.as_bool() {
                Some(t) => t,
                None => {
                    return HandlerOutcome::Failed {
                        class: "invalid_params".into(),
                        message: "ticked must be true or false".into(),
                    };
                }
            },
        };
        let now = self.clock.now();
        match configured(&*self.store, target.key, item, extension, now).await {
            Ok(true) => {}
            Ok(false) => {
                return HandlerOutcome::Failed {
                    class: "invalid_params".into(),
                    message: format!("no checklist item {item} checked by extension {extension}"),
                };
            }
            Err(e) => {
                return HandlerOutcome::Failed {
                    class: "store".into(),
                    message: e.to_string(),
                };
            }
        }
        let rule = format!("{ITEM_RULE_PREFIX}{item}");
        let detail = serde_json::json!({"extension": extension, "ticked": ticked});
        let mark = EngineMarkWrite {
            key: target.key,
            head_sha: target.head_sha,
            rule: &rule,
            detail: &detail,
            now,
        };
        if let Err(e) = self.store.merge_engine_mark(&mark).await {
            return HandlerOutcome::Failed {
                class: "store".into(),
                message: e.to_string(),
            };
        }
        let work = NewEngineWork {
            key: target.key,
            reason: WorkReason::Nudge,
            origin: WorkOrigin::Manual,
            origin_detail: Some("checklist item tick"),
            not_before: now,
            now,
        };
        if let Err(e) = self.store.enqueue_engine_work(&work).await {
            return HandlerOutcome::Failed {
                class: "store".into(),
                message: e.to_string(),
            };
        }
        // The queue row alone does not end the engine's sleep; the nudge does, on every replica.
        self.bus
            .emit(crate::events::Event::EngineNudge {
                repo: target.key.repo_path.clone(),
            })
            .await;
        HandlerOutcome::Done
    }
}
