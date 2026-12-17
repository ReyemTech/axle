//! What the engine does for `stack_order` (see `delivery::engine::decide::stack_order`): the
//! ordering subtask and its question, the rebase nudge to an upper PR's owner (or, with no
//! owner, the coordinator), the retarget
//! onto the chosen lower PR's branch, the escalation to the human, and closing the subtask.
//!
//! Every effect is safe to run again: the ask looks for the ordering mark (and, for a lost
//! attempt, the subtask by its title) before creating anything, the escalation records
//! `escalated_at` on the mark, notes are checked against the thread since a lost attempt,
//! and closing a closed task writes nothing but a `closed` flag a lost attempt left out.

use time::OffsetDateTime;
use uuid::Uuid;

use super::engine_effects::Effect;
use super::{DeliveryError, DeliveryService};
use crate::delivery::engine::decide::stack_order::{
    Coordinator, DECIDED_NOTE, LOCKED_NOTE, MARK_ASKED_AT, MARK_CLOSED, MARK_CLOSING,
    MARK_COORDINATOR, MARK_ESCALATED_AT, MARK_HEAD, MARK_TASK, MEMBER_HEAD, decided_answer,
    mark_rule, options, title,
};
use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;
use crate::domain::{
    Actor, Address, Importance, Message, MessageId, MessageKind, Task, TaskId, TaskPr, TaskStatus,
    WakeTrigger,
};
use crate::mcp::defuse;
use crate::service::tasks::{Caller, DoneScope, NewTask, TaskService};
use crate::store::{EngineMarkWrite, PrKey};

/// What the ordering question asks.
#[derive(Debug, Clone, Copy)]
pub struct OrderAsk<'a> {
    pub parent: i64,
    pub prs: &'a [i64],
    pub branch: &'a str,
    pub parent_task: Uuid,
    pub coordinator: Option<Uuid>,
    pub recommended: i64,
    /// The siblings the question offers (those that are not drafts).
    pub choices: &'a [i64],
    /// The one sibling that is not a draft, put at the bottom by the engine: the decision
    /// is posted as the answer instead of the question.
    pub decided: Option<i64>,
    pub body: &'a str,
}

/// The rebase an upper PR's owner is asked for.
#[derive(Debug, Clone, Copy)]
pub struct OrderRebase<'a> {
    pub lower: i64,
    pub lower_branch: &'a str,
    pub parent_branch: &'a str,
    pub upper_branch: &'a str,
    pub order_task: Uuid,
    /// Who carries it out when the upper PR's task has no owner (`None`: it has one).
    pub fallback: Option<Coordinator>,
}

/// The retarget of an upper PR onto PR `lower`'s branch `base`, the order chose.
#[derive(Debug, Clone, Copy)]
pub struct OrderRetarget<'a> {
    pub lower: i64,
    pub base: &'a str,
    pub order_task: Uuid,
    /// The coordinator carrying the order out when the upper PR's task has no owner.
    pub fallback: Option<Coordinator>,
}

/// A changed bottom refused while the earlier order is partly carried out.
#[derive(Debug, Clone, Copy)]
pub struct OrderLocked<'a> {
    pub order_task: Uuid,
    pub chosen: i64,
    pub lower: i64,
    pub lower_branch: &'a str,
    pub parent_branch: &'a str,
    pub moved: &'a [i64],
    pub coordinator: Option<Uuid>,
}

/// Whether an engine note in `task`'s thread reaches `to`: an agent that owns or created
/// the task. Never the human: the human's inbox gets a row only for an agent's post in the
/// thread of a task it created.
fn reaches(task: &Task, to: Coordinator) -> bool {
    match to {
        Coordinator::Agent(agent) => {
            let agent = crate::domain::AgentId::from(agent);
            task.owner_agent_id == Some(agent) || task.created_by.ids().0 == Some(agent)
        }
        Coordinator::Human => false,
    }
}

fn plain(s: &str) -> String {
    defuse(&s.replace('`', ""))
}

/// `s` as one shell word: as it is when it holds only characters a shell leaves alone,
/// else in single quotes. A branch name can hold `;`, `$`, `(`, `&`, `|` or quotes, and the
/// commands in these notes are meant to be copied into a shell.
fn sh(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/@+=,:%-".contains(c));
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The question in words.
fn question(prs: &[i64], branch: &str, recommended: Option<i64>) -> String {
    let rec = recommended.map_or(String::new(), |n| format!(" Recommended: #{n}."));
    format!(
        "Which PR goes at the bottom of the stack on `{}`?{rec} Pick a quick reply, or post \
         \"#N at the bottom\" in this thread (any of {}).",
        plain(branch),
        prs.iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// What closing an ordering task needs: the task, its set (to flag the mark) and whether
/// the order is in place (done) or the set broke (cancelled).
pub struct OrderClose<'a> {
    pub order_task: Uuid,
    pub parent: i64,
    pub prs: &'a [i64],
    pub done: bool,
}

impl DeliveryService {
    /// The ordering mark of the set, if written.
    async fn order_mark(
        &self,
        key: &PrKey,
        parent: i64,
        prs: &[i64],
    ) -> Result<(PrKey, String, Option<crate::store::EngineMark>), DeliveryError> {
        let parent_key = PrKey {
            number: parent,
            ..key.clone()
        };
        let rule = mark_rule(&key.repo_path, parent, prs);
        let mark = self
            .store
            .engine_marks(&parent_key)
            .await?
            .into_iter()
            .find(|m| m.rule == rule && m.head_sha == MARK_HEAD);
        Ok((parent_key, rule, mark))
    }

    /// Posts the ordering question in `task`'s thread, to `to` with the quick replies.
    async fn order_question(
        &self,
        task: &Task,
        to: Address,
        subject: String,
        body: String,
        prs: &[i64],
    ) -> Result<Message, DeliveryError> {
        let m = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to,
            subject: Some(subject),
            body,
            importance: Importance::High,
            task_id: Some(task.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: options(prs),
        };
        let m = self.store.insert_message(&m, None).await?;
        self.notifier().message_created(&m).await;
        Ok(m)
    }

    /// Posts the engine's own decision in the ordering task `task`'s thread (no quick
    /// replies, normal importance: nothing is asked).
    async fn order_answer(
        &self,
        task: &Task,
        to: Address,
        subject: String,
        body: String,
    ) -> Result<Message, DeliveryError> {
        let m = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to,
            subject: Some(subject),
            body,
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let m = self.store.insert_message(&m, None).await?;
        self.notifier().message_created(&m).await;
        Ok(m)
    }

    /// Wakes `agent` about stack ordering (fail-open: a failed wake is logged).
    async fn order_wake(&self, agent: Uuid) {
        if let Some(wake) = &self.wake
            && let Err(e) = wake.wake_agent(agent.into(), WakeTrigger::Restack).await
        {
            eprintln!("axl: failed to wake agent {agent} for a stack order: {e}");
        }
    }

    /// Sends `to`, the coordinator carrying out the order for upper PR `number` (its task
    /// `task` has no owner), the note `subject` / `body` that went to `task`'s thread,
    /// addressed to it in the ordering task `order_task`'s thread: a post in `task`'s
    /// thread reaches only its owner and creator, and never the human. Nothing is sent when
    /// the note there reaches `to` already, when the ordering task is gone, or when a post
    /// with `subject` is in the ordering task's thread at or after `since` (an earlier or
    /// lost attempt's; `None`: not looked for). Returns whether it was sent; an agent `to`
    /// is woken by the caller.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn order_fallback(
        &self,
        task: &Task,
        number: i64,
        order_task: Uuid,
        to: Coordinator,
        subject: &str,
        body: &str,
        since: Option<OffsetDateTime>,
    ) -> Result<bool, DeliveryError> {
        if reaches(task, to) {
            return Ok(false);
        }
        let Some(order) = self.store.get_task(TaskId::from(order_task)).await? else {
            return Ok(false);
        };
        if self.noted_since(&order, subject, since).await? {
            return Ok(false);
        }
        let m = Message {
            id: MessageId::new(),
            project_id: Some(order.project_id),
            from: Actor::Human,
            to: match to {
                Coordinator::Agent(a) => Address::Agent(a.into()),
                Coordinator::Human => Address::Human,
            },
            subject: Some(subject.to_string()),
            body: format!(
                "PR #{number}'s task {} (\"{}\") has no owner, so you, the coordinator, are \
                 asked to carry this out.\n\n{body}",
                task.id,
                plain(&task.title)
            ),
            importance: Importance::High,
            task_id: Some(order.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let m = self.store.insert_message(&m, None).await?;
        self.notifier().message_created(&m).await;
        Ok(true)
    }

    /// Asks for the order of a sibling set (`stack_order`): creates the ordering task
    /// `related` to `ask.parent_task`, posts the question with one quick reply per sibling to the
    /// coordinator agent (woken) or the human (a Needs you card), and writes the ordering
    /// mark on the parent PR. Nothing is done when the mark is there already; a lost attempt
    /// that created the task finds it again by its title among the parent's links.
    pub async fn engine_stack_order_ask(
        &self,
        tasks: &TaskService,
        key: &PrKey,
        ask: OrderAsk<'_>,
    ) -> Result<Effect, DeliveryError> {
        let (parent_key, rule, mark) = self.order_mark(key, ask.parent, ask.prs).await?;
        // A mark whose task the engine closed is an earlier round: this set formed again.
        let replaces = match mark {
            Some(m) if m.detail[MARK_CLOSED].as_bool() == Some(true) => true,
            Some(m) => {
                return Ok(Effect::Already(format!(
                    "the ordering task {} was asked already",
                    m.detail[MARK_TASK].as_str().unwrap_or("?")
                )));
            }
            None => false,
        };
        let Some(parent) = self.store.get_task(TaskId::from(ask.parent_task)).await? else {
            return Ok(Effect::Failed {
                class: "not_found".into(),
                message: format!("parent task {} is gone", ask.parent_task),
                retry: false,
            });
        };
        let subject = title(ask.prs, ask.branch);
        // A lost attempt's ordering task, linked to the parent task.
        let mut existing = None;
        for l in self.store.task_links(parent.id).await? {
            if l.kind != crate::domain::LinkKind::Relates {
                continue;
            }
            if let Some(t) = self.store.get_task(l.other(parent.id)).await?
                && t.title == subject
                && matches!(t.created_by, Actor::Human)
                && !matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled)
            {
                existing = Some(t);
                break;
            }
        }
        let reused = existing.is_some();
        let order = match existing {
            Some(t) => t,
            None => {
                // Routed to the coordinator agent alone: eligible only for its host and
                // harness (an agent is one per project, host and harness), so neither
                // autonomy pickup nor another agent's claim takes it.
                let eligibility = match ask.coordinator {
                    Some(a) => match self.store.get_agent(a.into()).await? {
                        Some(agent) => crate::domain::Eligibility {
                            harness: Some(agent.harness),
                            host: Some(agent.host),
                        },
                        None => crate::domain::Eligibility::default(),
                    },
                    None => crate::domain::Eligibility::default(),
                };
                // A top-level task `related` to the parent task, never its child: finishing
                // or cancelling a last live child steps the parent (to review, its lease
                // cleared) while the parent's own PR is still in flight.
                let created = tasks
                    .create(
                        Caller::Human,
                        NewTask {
                            project_id: parent.project_id,
                            title: subject.clone(),
                            body: defuse(ask.body),
                            requires_plan: Some(false),
                            eligibility,
                            ..NewTask::default()
                        },
                    )
                    .await;
                let created = match created {
                    Ok(t) => t,
                    Err(e) => {
                        return Ok(Effect::Failed {
                            class: "task".into(),
                            message: e.to_string(),
                            retry: true,
                        });
                    }
                };
                let link = [(parent.id, crate::domain::LinkKind::Relates)];
                match tasks.relate(Caller::Human, created.id, &link, &[]).await {
                    Ok(t) => t,
                    Err(e) => {
                        // Not left behind unlinked; the next attempt creates it again.
                        let _ = tasks.cancel(Caller::Human, created.id).await;
                        return Ok(Effect::Failed {
                            class: "task".into(),
                            message: format!("linking the ordering task to its parent: {e}"),
                            retry: true,
                        });
                    }
                }
            }
        };
        let to = ask
            .coordinator
            .map_or(Address::Human, |a| Address::Agent(a.into()));
        match ask.decided {
            // The engine's own decision, posted as the answer (`stack_order::answer` reads
            // it): no question, no quick replies, nobody woken. The order is carried out
            // next, and a later "#N at the bottom" post still replaces it.
            Some(lower) => {
                // A lost attempt that posted the decision already: not posted again, or it
                // would replace a human's "#N at the bottom" posted since.
                let posted =
                    reused
                        && self.store.task_thread(order.id).await?.iter().any(|m| {
                            m.kind == MessageKind::System && m.body.contains(DECIDED_NOTE)
                        });
                if !posted {
                    self.order_answer(&order, to, subject.clone(), decided_answer(lower))
                        .await?;
                }
            }
            None => {
                self.order_question(
                    &order,
                    to,
                    subject.clone(),
                    question(ask.choices, ask.branch, Some(ask.recommended)),
                    ask.choices,
                )
                .await?;
                if let Some(agent) = ask.coordinator {
                    self.order_wake(agent).await;
                }
            }
        }
        let detail = serde_json::json!({
            MARK_TASK: order.id.to_string(),
            MARK_COORDINATOR: ask.coordinator.map(|a| a.to_string()),
            MARK_ESCALATED_AT: null,
            MARK_ASKED_AT: self
                .clock
                .now()
                .format(&time::format_description::well_known::Rfc3339)
                .ok(),
        });
        let write = EngineMarkWrite {
            key: &parent_key,
            head_sha: MARK_HEAD,
            rule: &rule,
            detail: &detail,
            now: self.clock.now(),
        };
        // A pointer on each sibling first: once the parent merges or closes, GitHub retargets
        // the siblings and their chain no longer reaches the parent's mark, but their passes
        // still find the round through this (written once; a later round reuses it).
        let pointer = serde_json::json!({ "parent": ask.parent });
        for n in ask.prs {
            let member = PrKey {
                number: *n,
                ..key.clone()
            };
            self.store
                .put_engine_mark(&EngineMarkWrite {
                    key: &member,
                    head_sha: MEMBER_HEAD,
                    rule: &rule,
                    detail: &pointer,
                    now: self.clock.now(),
                })
                .await?;
        }
        if replaces {
            self.store.update_engine_mark(&write).await?;
        } else {
            self.store.put_engine_mark(&write).await?;
        }
        Ok(Effect::Done(format!(
            "asked {} in the ordering task {}",
            match ask.coordinator {
                Some(a) => format!("coordinator agent {a}"),
                None => "the human".into(),
            },
            order.id
        )))
    }

    /// The rebase nudge for upper PR `pr` (`stack_order`): a note in its task with the exact
    /// commands, and a wake of its owner (and of `r.fallback`, the coordinator, when it is an
    /// agent). A coordinator the note does not reach (an agent that neither owns nor created
    /// the task, or the human) also gets the commands addressed to it, in the ordering
    /// task's thread ([`Self::order_fallback`]).
    pub async fn engine_stack_order_wake(
        &self,
        task: &Task,
        pr: &TaskPr,
        r: OrderRebase<'_>,
        since: Option<OffsetDateTime>,
    ) -> Result<Effect, DeliveryError> {
        let number = pr.number.unwrap_or_default();
        let (lower_b, parent_b, upper_b) = (
            plain(r.lower_branch),
            plain(r.parent_branch),
            plain(r.upper_branch),
        );
        let subject = format!("Rebase PR #{number} onto PR #{}", r.lower);
        let body = format!(
            "The ordering task {} put PR #{} at the bottom of the stack on `{parent_b}`, so PR \
             #{number} goes on top of it. From the PR's checkout, run:\n\n\
             `git fetch origin && git rebase --onto {} {} {}`\n\n`git push --force-with-lease`\n\n\
             Once the push shows on GitHub, Axle retargets PR #{number} onto `{lower_b}` and \
             stacks it.\n\nPR: {}",
            r.order_task,
            r.lower,
            sh(&format!("origin/{lower_b}")),
            sh(&format!("origin/{parent_b}")),
            sh(&upper_b),
            pr.url
        );
        let effect = self
            .engine_note(
                task,
                subject.clone(),
                body.clone(),
                true,
                WakeTrigger::Restack,
                crate::domain::TaskEventKind::CiChanged,
                since,
            )
            .await?;
        // A post in the task's thread reaches only its owner and creator: a coordinator that
        // is neither (an unowned task the human or another agent created), or the human, gets
        // the commands addressed to it, in the ordering task's thread (the upper task's shows
        // them once already). Also after a lost attempt posted the note but not this: the
        // subject is the idempotency key, read back from that thread.
        let sent = match r.fallback {
            Some(to) => {
                self.order_fallback(task, number, r.order_task, to, &subject, &body, since)
                    .await?
            }
            None => false,
        };
        if (sent || matches!(effect, Effect::Done(_)))
            && let Some(Coordinator::Agent(agent)) = r.fallback
        {
            self.order_wake(agent).await;
        }
        Ok(effect)
    }

    /// Retargets `pr` onto `base`, the branch of PR `lower` it was rebased onto
    /// (`client`: the write credential; `None`: only the note with the `gh` command), then
    /// notes it once. `r.fallback`: the coordinator carrying the order
    /// out when `task` has no owner; without a credential, it gets the command addressed to
    /// it in the ordering task's thread, once per ordering task, when the note does not
    /// reach it.
    pub async fn engine_stack_order_retarget(
        &self,
        client: Option<&GithubClient>,
        task: &Task,
        pr: &TaskPr,
        r: OrderRetarget<'_>,
    ) -> Result<Effect, DeliveryError> {
        let OrderRetarget {
            lower,
            base,
            order_task,
            fallback,
        } = r;
        let number = pr.number.unwrap_or_default();
        if let Some(client) = client {
            let repo = RepoRef::parse(&pr.repo).ok_or_else(|| {
                DeliveryError::BadPrUrl(format!("not a GitHub repository: {}", pr.repo))
            })?;
            if pr.base_ref.as_deref() != Some(base)
                && let Err(e) = client.retarget(&repo, number, base).await
            {
                if e != crate::delivery::github::client::GhError::Unexpected(422) {
                    return Ok(Effect::Forge(e));
                }
                // GitHub refuses changing the base of a registered stack. The REST
                // 422 does not expose a stable machine-readable reason, so phrase the
                // recovery command conditionally.
                let subject = format!("Relink stack for PR #{number} (order {order_task})");
                // `gh stack unstack` takes the stack's number, not a PR's, and removes every
                // member: the relink keeps its open PRs, with `lower` just below this one.
                let (stack, link) = match client.stack_for_pr(&repo, number).await {
                    Ok(Some(st)) => (st.number.to_string(), relink_order(&st, lower, number)),
                    _ => ("<stack-number>".to_string(), vec![lower, number]),
                };
                let link = link
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(" ");
                let body = format!(
                    "GitHub refused to retarget PR #{number} onto PR #{lower}'s branch `{}`: \
                     {e}. If this PR is in a registered GitHub stack, unstack it (the stack \
                     number GitHub's stack page shows) and link it again in the chosen \
                     order, bottom to top:\n\n`gh stack unstack {stack} && \
                     gh stack link {link}`\n\nAxle retries the retarget.\n\nPR: {}",
                    plain(base),
                    pr.url
                );
                self.stack_note(task, subject.clone(), body.clone(), true)
                    .await?;
                if let Some(to) = fallback {
                    let sent = self
                        .order_fallback(
                            task,
                            number,
                            order_task,
                            to,
                            &subject,
                            &body,
                            Some(OffsetDateTime::UNIX_EPOCH),
                        )
                        .await?;
                    if sent && let Coordinator::Agent(agent) = to {
                        self.order_wake(agent).await;
                    }
                }
                // Retryable: once the stack is relinked, the retarget goes through.
                return Ok(Effect::Failed {
                    class: "retarget_refused".into(),
                    message: format!(
                        "GitHub refused to retarget PR #{number}; posted stack relinking guidance"
                    ),
                    retry: true,
                });
            }
        }
        let b = plain(base);
        let (subject, body) = match client {
            Some(_) => (
                format!("Stacked PR #{number} retargeted onto PR #{lower}"),
                format!(
                    "PR #{number} was rebased onto PR #{lower}, the bottom its ordering task \
                     chose, so it now targets `{b}`. Axle registers the stack next.\n\nPR: {}",
                    pr.url
                ),
            ),
            None => (
                format!("Retarget PR #{number} onto PR #{lower}"),
                format!(
                    "PR #{number} was rebased onto PR #{lower}, the bottom its ordering task \
                     chose. Axle has no write credential for this repository; retarget it \
                     with `gh pr edit {number} --base {}`.\n\nPR: {}",
                    sh(&b),
                    pr.url
                ),
            ),
        };
        self.stack_note(task, subject.clone(), body.clone(), true)
            .await?;
        // The command needs someone to run it: as for the rebase, a coordinator the note in
        // the upper task's thread does not reach gets it addressed to it, once per ordering
        // task (the subject, read back from that whole thread, as `stack_note` reads the
        // upper task's).
        let mut sent = false;
        if client.is_none()
            && let Some(to) = fallback
        {
            sent = self
                .order_fallback(
                    task,
                    number,
                    order_task,
                    to,
                    &subject,
                    &body,
                    Some(OffsetDateTime::UNIX_EPOCH),
                )
                .await?;
            if sent && let Coordinator::Agent(agent) = to {
                self.order_wake(agent).await;
            }
        }
        Ok(Effect::Done(match client {
            Some(_) => format!("retargeted PR #{number} onto `{base}`"),
            None if sent => {
                format!("told the coordinator to retarget PR #{number} onto `{base}`")
            }
            None => format!("told the owner to retarget PR #{number} onto `{base}`"),
        }))
    }

    /// Tells the coordinator (agent, woken; or the human) in the ordering task's thread that
    /// a newer answer naming `l.chosen` at the bottom is refused: the earlier order is partly
    /// carried out, and reversing it in place would make the branches depend on each other
    /// in a loop. The note says how to undo the moves first. Once per answer (the rule reads
    /// the note back); a lost attempt's note is found by its subject.
    pub async fn engine_stack_order_locked(
        &self,
        l: OrderLocked<'_>,
        since: Option<OffsetDateTime>,
    ) -> Result<Effect, DeliveryError> {
        let Some(order) = self.store.get_task(TaskId::from(l.order_task)).await? else {
            return Ok(Effect::Already(format!(
                "the ordering task {} is gone",
                l.order_task
            )));
        };
        let subject = format!("PR #{} stays at the bottom", l.lower);
        if self.noted_since(&order, &subject, since).await? {
            return Ok(Effect::Already(format!(
                "\"{subject}\" was posted by an earlier attempt"
            )));
        }
        let (lower_b, parent_b) = (plain(l.lower_branch), plain(l.parent_branch));
        let moved = l
            .moved
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let undo = l
            .moved
            .iter()
            .map(|n| format!("`gh pr edit {n} --base {}`", sh(&parent_b)))
            .collect::<Vec<_>>()
            .join(", ");
        let body = format!(
            "{LOCKED_NOTE}: {moved} already target `{lower_b}`, above PR #{lower}, so the newer \
             answer \"#{chosen} at the bottom\" is not applied (it would make the branches \
             depend on each other in a loop). Axle keeps PR #{lower} at the bottom.\n\nTo put \
             PR #{chosen} at the bottom instead, move them back first: {undo}, and rebase each \
             back with `git rebase --onto {onto} {from} <branch>` and \
             `git push --force-with-lease`. Then post \"#{chosen} at the bottom\" again.",
            lower = l.lower,
            chosen = l.chosen,
            onto = sh(&format!("origin/{parent_b}")),
            from = sh(&format!("origin/{lower_b}")),
        );
        let to = l
            .coordinator
            .map_or(Address::Human, |a| Address::Agent(a.into()));
        let m = Message {
            id: MessageId::new(),
            project_id: Some(order.project_id),
            from: Actor::Human,
            to,
            subject: Some(subject.clone()),
            body,
            importance: Importance::High,
            task_id: Some(order.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let m = self.store.insert_message(&m, None).await?;
        self.notifier().message_created(&m).await;
        if let Some(agent) = l.coordinator {
            self.order_wake(agent).await;
        }
        Ok(Effect::Done(format!("posted \"{subject}\"")))
    }

    /// Escalates the unanswered ordering question to the human (a Needs you card with one
    /// quick reply per sibling in `choices`, those that are not drafts), once:
    /// `escalated_at` on the mark.
    pub async fn engine_stack_order_escalate(
        &self,
        key: &PrKey,
        order_task: Uuid,
        parent: i64,
        prs: &[i64],
        choices: &[i64],
    ) -> Result<Effect, DeliveryError> {
        let (parent_key, rule, mark) = self.order_mark(key, parent, prs).await?;
        let Some(mark) = mark else {
            return Ok(Effect::Already(
                "no ordering mark: nothing to escalate".into(),
            ));
        };
        if !mark.detail[MARK_ESCALATED_AT].is_null() {
            return Ok(Effect::Already("escalated to the human already".into()));
        }
        let Some(order) = self.store.get_task(TaskId::from(order_task)).await? else {
            return Ok(Effect::Already(format!(
                "the ordering task {order_task} is gone"
            )));
        };
        let branch = order
            .title
            .rsplit_once(" on ")
            .map_or(String::new(), |(_, b)| b.to_string());
        let body = format!(
            "The coordinator has not answered within `needs_you.escalate_after_hours`. {}",
            question(choices, &branch, None)
        );
        self.order_question(&order, Address::Human, order.title.clone(), body, choices)
            .await?;
        let now = self.clock.now();
        let mut detail = mark.detail.clone();
        detail[MARK_ESCALATED_AT] = serde_json::Value::String(
            now.format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
        );
        self.store
            .update_engine_mark(&EngineMarkWrite {
                key: &parent_key,
                head_sha: MARK_HEAD,
                rule: &rule,
                detail: &detail,
                now,
            })
            .await?;
        Ok(Effect::Done(format!(
            "asked the human in the ordering task {order_task}"
        )))
    }

    /// Sets `name` (true) on the set's ordering mark while it names `order_task`; with
    /// `if_closing`, only on a mark an engine close began (`closing`) and did not finish.
    async fn order_flag(
        &self,
        key: &PrKey,
        parent: i64,
        prs: &[i64],
        order_task: Uuid,
        name: &str,
        if_closing: bool,
    ) -> Result<(), DeliveryError> {
        let (parent_key, rule, mark) = self.order_mark(key, parent, prs).await?;
        let Some(m) = mark else {
            return Ok(());
        };
        let d = &m.detail;
        if d[MARK_TASK].as_str() != Some(order_task.to_string().as_str())
            || d[name].as_bool() == Some(true)
            || (if_closing && d[MARK_CLOSING].as_bool() != Some(true))
        {
            return Ok(());
        }
        let mut detail = d.clone();
        detail[name] = serde_json::Value::Bool(true);
        self.store
            .update_engine_mark(&EngineMarkWrite {
                key: &parent_key,
                head_sha: MARK_HEAD,
                rule: &rule,
                detail: &detail,
                now: self.clock.now(),
            })
            .await?;
        Ok(())
    }

    /// Closes the ordering task: done (the order is in place) or cancelled (the set broke).
    pub async fn engine_stack_order_close(
        &self,
        tasks: &TaskService,
        key: &PrKey,
        close: OrderClose<'_>,
    ) -> Result<Effect, DeliveryError> {
        let OrderClose {
            order_task,
            parent,
            prs,
            done,
        } = close;
        let id = TaskId::from(order_task);
        match self.store.get_task(id).await? {
            None => return Ok(Effect::Already(format!("task {order_task} is gone"))),
            Some(t) if matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled) => {
                // An earlier attempt closed it and lost the `closed` write: finish that. A
                // task closed by hand (no `closing`) stays unflagged, so it is not asked again.
                self.order_flag(key, parent, prs, order_task, MARK_CLOSED, true)
                    .await?;
                return Ok(Effect::Already(format!(
                    "task {order_task} is {} already",
                    t.status.as_str()
                )));
            }
            Some(_) => {}
        }
        // `closing` before the close, `closed` (a set that forms again later is asked anew)
        // only once it succeeded: a failed close leaves the round open, and is retried.
        self.order_flag(key, parent, prs, order_task, MARK_CLOSING, false)
            .await?;
        let closed = if done {
            tasks
                .mark_done_by_human(
                    id,
                    Some("the stack order is in place".into()),
                    DoneScope::Only,
                )
                .await
        } else {
            tasks.cancel(Caller::Human, id).await
        };
        if let Err(e) = closed {
            return Ok(Effect::Moved(format!(
                "the ordering task {order_task}: {e}"
            )));
        }
        self.order_flag(key, parent, prs, order_task, MARK_CLOSED, false)
            .await?;
        Ok(Effect::Done(format!(
            "{} the ordering task {order_task}",
            if done { "completed" } else { "cancelled" }
        )))
    }
}

/// The PRs to link again after unstacking `stack`, bottom to top: its open members, with
/// `lower` moved just below `upper`.
fn relink_order(
    stack: &crate::delivery::github::stacks::RemoteStack,
    lower: i64,
    upper: i64,
) -> Vec<i64> {
    let mut out = Vec::new();
    for p in stack.pull_requests.iter().filter(|p| p.state != "closed") {
        if p.number == lower {
            continue;
        }
        if p.number == upper {
            out.push(lower);
        }
        out.push(p.number);
    }
    if !out.contains(&upper) {
        out.extend([lower, upper]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{relink_order, sh};

    #[test]
    fn branch_names_are_one_shell_word() {
        assert_eq!(sh("origin/feat/a-1.2"), "origin/feat/a-1.2");
        assert_eq!(sh("feat;rm -rf ~"), "'feat;rm -rf ~'");
        assert_eq!(sh("x$(id)"), "'x$(id)'");
        assert_eq!(sh("it's"), r"'it'\''s'");
    }

    #[test]
    fn relink_keeps_the_stack_and_puts_lower_below_upper() {
        let st: crate::delivery::github::stacks::RemoteStack = serde_json::from_value(
            serde_json::json!({"id": 3, "number": 3, "open": true, "pull_requests": [
                {"number": 4, "state": "closed"}, {"number": 5, "state": "open"},
                {"number": 7, "state": "open"}, {"number": 9, "state": "open"}
            ]}),
        )
        .unwrap();
        assert_eq!(relink_order(&st, 6, 7), vec![5, 6, 7, 9]);
    }
}
