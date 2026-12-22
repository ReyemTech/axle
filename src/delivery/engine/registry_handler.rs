//! The `axle.registry` action handler: performs the matched declarative rules of one
//! `registry` decision (`decide::registry_rule`).
//!
//! It runs inside the executor's live path (the outer send is claimed in the ledger, and the
//! write client spends the engine's GitHub budget). Each live entry also claims its own send
//! (`engine_sends`, keyed by PR, head, registry, extension, version and checksum), so one entry's failure never
//! repeats another's comment when the decision is retried. A `shadow` entry is recorded in
//! the decision's detail and never performed.
//!
//! A `remote.action` entry posts the PR key and the rule's payload to an approved `action`
//! extension of the rule's own registry, signed, through `service::registry::remote`. Its
//! send key is the idempotency key the receiver sees (`X-Axle-Delivery`); its answer is
//! never acted on, so a remote action can never merge, approve or complete.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::decide::Action;
use super::decide::registry_rule::{ACTION_KIND, RULE};
use super::execute::{MAX_SEND_ATTEMPTS, SEND_LEASE, backoff};
use super::registry::{ActionHandler, ActionTarget, HandlerOutcome};
use crate::clock::Clock;
use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;
use crate::service::delivery::DeliveryService;
use crate::service::delivery::engine_effects::Effect;
use crate::store::{
    EngineMarkWrite, EngineSendClaim, EngineSendFinish, SendClaim, SendState, Store,
};

pub struct RegistryHandler {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    client: Arc<GithubClient>,
    delivery: Arc<DeliveryService>,
    remote: Option<Arc<crate::service::registry::remote::Remote>>,
}

impl RegistryHandler {
    /// Sends `remote.action` entries through `remote`; without one they fail.
    pub fn with_remote(mut self, remote: Arc<crate::service::registry::remote::Remote>) -> Self {
        self.remote = Some(remote);
        self
    }

    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        client: Arc<GithubClient>,
        delivery: Arc<DeliveryService>,
    ) -> Self {
        Self {
            store,
            clock,
            client,
            delivery,
            remote: None,
        }
    }

    /// Posts a `remote.action` entry to its approved `action` extension.
    async fn remote_action(
        &self,
        target: &ActionTarget<'_>,
        registry: &str,
        rule: &str,
        action: &Value,
        send_key: &str,
    ) -> Result<String, (String, String)> {
        use crate::service::registry::remote::{MAX_ACTION_BYTES, approved_remote, pr_key};
        let remote = self.remote.as_ref().ok_or((
            "no_remote".to_string(),
            "remote actions are off".to_string(),
        ))?;
        let store_err = |e: crate::store::StoreError| ("store".to_string(), e.to_string());
        let task = target
            .task_id
            .ok_or(("no_task".to_string(), "the PR has no task".to_string()))?;
        let project = self
            .store
            .get_task(task.into())
            .await
            .map_err(store_err)?
            .ok_or(("no_task".to_string(), "the task is gone".to_string()))?
            .project_id;
        let name = action["extension"].as_str().unwrap_or_default();
        // Only an enabled approval of an `action` entry from the rule's own registry.
        let ext = approved_remote(&*self.store, project, "action")
            .await
            .map_err(store_err)?
            .into_iter()
            .find(|a| a.name == name && a.registry_id.to_string() == registry)
            .ok_or_else(|| {
                (
                    "not_approved".to_string(),
                    format!("no approved action extension {name} in the rule's registry"),
                )
            })?;
        let body = json!({
            "schema": "axle.action/1",
            "extension": ext.name,
            "version": ext.version,
            "rule": rule,
            "pr": pr_key(&target.key.host, &target.key.repo_path, target.key.number, target.head_sha),
            "payload": action["payload"],
        });
        let delivery = &crate::service::registry::sha256_hex(send_key.as_bytes())[..32];
        let out = remote.post(&ext, &body, delivery, MAX_ACTION_BYTES).await;
        let outcome = out.as_ref().map_or_else(|e| e.class(), |_| "ok");
        remote
            .audit(project.as_uuid(), &ext, "extension.action_call", outcome)
            .await
            .map_err(store_err)?;
        out.map(|_| format!("sent to {name}"))
            .map_err(|e| (e.class().to_string(), format!("{name}: {e}")))
    }

    /// Performs one entry's action: `Ok(what)` or `Err((class, message))`.
    async fn perform(
        &self,
        repo: &RepoRef,
        target: &ActionTarget<'_>,
        name: &str,
        registry: &str,
        action: &Value,
        send_key: &str,
        retry: bool,
    ) -> Result<String, (String, String)> {
        // On a retry, when the send was first claimed: an earlier attempt's note is newer.
        let since = if retry {
            match self.store.engine_send(send_key).await {
                Ok(row) => row.map(|r| r.created_at),
                Err(e) => return Err(("store".into(), e.to_string())),
            }
        } else {
            None
        };
        let number = target.key.number;
        let text = |k: &str| action[k].as_str().unwrap_or_default().to_string();
        let gh = |e: crate::delivery::github::client::GhError| {
            (super::perform::gh_class(&e), e.to_string())
        };
        match action["kind"].as_str() {
            Some("pr.comment") => {
                // An earlier attempt's comment may be there though its answer was lost.
                let marker = format!(
                    "<!-- axle-rule:{} -->",
                    &crate::service::registry::sha256_hex(send_key.as_bytes())[..16]
                );
                if retry {
                    let comments = self.client.issue_comments(repo, number).await.map_err(gh)?;
                    if comments
                        .iter()
                        .any(|c| c["body"].as_str().is_some_and(|b| b.contains(&marker)))
                    {
                        return Ok("commented by an earlier attempt".into());
                    }
                }
                let body = format!(
                    "{}\n\n<sub>Posted by the Axle rule `{name}`.</sub>\n{marker}",
                    text("body")
                );
                self.client
                    .post_comment(repo, number, &body)
                    .await
                    .map_err(gh)?;
                Ok("commented".into())
            }
            Some("pr.label") => {
                let label = text("label");
                let added = self
                    .client
                    .add_plain_pr_labels(repo, number, std::slice::from_ref(&label))
                    .await
                    .map_err(gh)?;
                Ok(if added {
                    format!("labelled {label}")
                } else {
                    // `pr_labels` would take it off again on its next pass.
                    format!("not labelled: {label} is an Axle-managed label")
                })
            }
            Some("remote.action") => {
                self.remote_action(target, registry, name, action, send_key)
                    .await
            }
            Some("task.note") => {
                let Some(task) = target.task_id else {
                    return Err(("no_task".into(), "the PR has no task".into()));
                };
                match self
                    .delivery
                    .engine_registry_note(task.into(), number, name, &text("body"), since)
                    .await
                {
                    Ok(Effect::Done(what) | Effect::Already(what)) => Ok(what),
                    Ok(_) => Err(("note".into(), "the note was not posted".into())),
                    Err(e) => Err(("store".into(), e.to_string())),
                }
            }
            // `parse_rule` makes nothing else; a payload that says otherwise is not acted on.
            other => Err(("invalid_action".into(), format!("unknown action {other:?}"))),
        }
    }
}

#[async_trait]
impl ActionHandler for RegistryHandler {
    fn kind(&self) -> &str {
        ACTION_KIND
    }

    async fn execute(&self, action: &Action, target: &ActionTarget<'_>) -> HandlerOutcome {
        let Some(repo) = RepoRef::parse(&target.key.repo_path) else {
            return HandlerOutcome::Failed {
                class: "invalid_repo".into(),
                message: "the pull request repository path is invalid".into(),
            };
        };
        let detail = action.kind.detail();
        let entries = detail["entries"].as_array().cloned().unwrap_or_default();
        let mut sent = 0;
        let mut failed: Vec<String> = Vec::new();
        let mut refused: Vec<String> = Vec::new();
        for e in entries.iter().filter(|e| e["mode"] == "live") {
            let name = e["name"].as_str().unwrap_or_default();
            // The approval must grant the action's permission (`pr.comment`, `pr.label`,
            // `task.note`); without it the action is recorded here and never sent.
            let word = e["action"]["kind"].as_str().unwrap_or_default();
            let granted = e["permissions"]
                .as_array()
                .is_some_and(|p| p.iter().any(|w| w.as_str() == Some(word)));
            if !granted {
                refused.push(format!("{name}: its approval does not grant {word}"));
                continue;
            }
            let version = e["version"].as_str().unwrap_or_default();
            // Two registries may hold a rule of the same name and version, and a changed
            // rule (a new checksum) acts again.
            let registry = e["registry"].as_str().unwrap_or_default();
            let checksum = e["checksum"].as_str().unwrap_or_default();
            let send_key = format!(
                "registry:{}/{}#{}@{}:{registry}:{name}@{version}:{checksum}",
                target.key.host, target.key.repo_path, target.key.number, target.head_sha
            );
            let now = self.clock.now();
            let claim = self
                .store
                .claim_engine_send(&EngineSendClaim {
                    key: target.key,
                    head_sha: target.head_sha,
                    rule: RULE,
                    action_kind: ACTION_KIND,
                    task_id: target.task_id,
                    send_key: &send_key,
                    lease: SEND_LEASE,
                    max_attempts: MAX_SEND_ATTEMPTS,
                    now,
                })
                .await;
            let (attempt, resumed) = match claim {
                Ok(SendClaim::Claimed {
                    attempt,
                    resumed_from,
                }) => (attempt, resumed_from.is_some()),
                // Done, or given up: this entry is finished either way.
                Ok(SendClaim::Finished(_) | SendClaim::GaveUp(_)) => continue,
                Ok(SendClaim::Busy(_) | SendClaim::Waiting(_)) => {
                    failed.push(format!("{name}: not due yet"));
                    continue;
                }
                Err(err) => {
                    failed.push(format!("{name}: {err}"));
                    continue;
                }
            };
            let retry = attempt > 1 || resumed;
            let out = self
                .perform(
                    &repo,
                    target,
                    name,
                    registry,
                    &e["action"],
                    &send_key,
                    retry,
                )
                .await;
            let (state, class, reason, next) = match &out {
                Ok(what) => (SendState::Sent, None, what.clone(), None),
                Err((class, message)) => (
                    SendState::Failed,
                    Some(class.as_str()),
                    message.clone(),
                    Some(now + backoff(attempt)),
                ),
            };
            if let Err(err) = self
                .store
                .finish_engine_send(&EngineSendFinish {
                    send_key: &send_key,
                    attempt,
                    state,
                    error_class: class,
                    reason: &reason,
                    next_attempt_at: next,
                    refund: false,
                    now,
                })
                .await
            {
                failed.push(format!("{name}: {err}"));
                continue;
            }
            match out {
                Ok(_) => sent += 1,
                Err((_, message)) => failed.push(format!("{name}: {message}")),
            }
        }
        if !failed.is_empty() {
            return HandlerOutcome::Failed {
                class: "registry_rule".into(),
                message: failed.join("; "),
            };
        }
        // The decision is satisfied at this head from now on (`RegistryRule::decide`).
        let mark = json!({ "key": action.idempotency_key });
        let write = EngineMarkWrite {
            key: target.key,
            head_sha: target.head_sha,
            rule: RULE,
            detail: &mark,
            now: self.clock.now(),
        };
        let stored = match self.store.put_engine_mark(&write).await {
            Ok(true) => Ok(()),
            Ok(false) => self.store.update_engine_mark(&write).await.map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = stored {
            return HandlerOutcome::Failed {
                class: "store".into(),
                message: e.to_string(),
            };
        }
        if sent > 0 {
            HandlerOutcome::Done
        } else if !refused.is_empty() {
            HandlerOutcome::Skipped {
                reason: format!("not sent: {}", refused.join("; ")),
            }
        } else {
            HandlerOutcome::Skipped {
                reason: "no live declarative rule had anything left to do (shadow entries are recorded only)".into(),
            }
        }
    }
}
