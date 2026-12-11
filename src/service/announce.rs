//! Publishing task changes and telling a parent's thread about its children, shared by the
//! task and delivery services.

use std::sync::Arc;

use crate::clock::Clock;
use crate::domain::{
    Actor, Address, Importance, Message, MessageId, MessageKind, Task, TaskEventKind, TaskId,
    TaskStatus, TokenId, WakeTrigger,
};
use crate::events::{Event, EventBus, TaskAudience};
use crate::service::throttle::SessionThrottle;
use crate::service::wake::WakeService;
use crate::store::{Store, TaskFilter, Unblocked};

/// Publishes events and posts the automatic parent-thread messages. Every failure is logged:
/// the change being announced has already committed.
#[derive(Clone)]
pub(crate) struct Notifier {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    events: Option<EventBus>,
    /// Wakes a parent's owner after its thread gets a child note.
    wake: Option<Arc<WakeService>>,
    /// Told when a change leaves a task leased to a session (see `changed`).
    throttle: Option<Arc<SessionThrottle>>,
}

impl Notifier {
    pub(crate) fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        events: Option<EventBus>,
    ) -> Self {
        Self {
            store,
            clock,
            events,
            wake: None,
            throttle: None,
        }
    }

    /// Resets the renewal throttle of every session a published change leaves holding a
    /// lease (see `changed`).
    pub(crate) fn with_throttle(mut self, throttle: Option<Arc<SessionThrottle>>) -> Self {
        self.throttle = throttle;
        self
    }

    /// Wakes the session holding a parent task after each child note posted to its thread.
    pub(crate) fn with_wake(mut self, wake: Option<Arc<WakeService>>) -> Self {
        self.wake = wake;
        self
    }

    pub(crate) async fn changed(&self, task: &Task, kind: TaskEventKind) {
        // Every change that hands a session a lease is published here: a claim, a takeover,
        // an approved plan, a new parent, a reopen back to `claimed`, and a dependent that
        // a finished task (or a satisfied blocker) gives back to its live owner. That
        // session's next request renews, so a short lease taken just after a "holds
        // nothing" check is not left waiting out the throttle.
        if let Some(throttle) = &self.throttle
            && let Some(session) = task.owner_session_id
            && matches!(task.status, TaskStatus::Claimed | TaskStatus::Planning)
            && task.lease_expires_at.is_some()
        {
            throttle.leases_changed(session);
        }
        // A task that closes with a PR still open ends that PR's overlaps (its `pr`
        // reservations are live only while the task is open), recorded once here.
        if matches!(
            kind,
            TaskEventKind::Done
                | TaskEventKind::Cancelled
                | TaskEventKind::RequestDeclined
                | TaskEventKind::Delivered
        ) && let Err(e) =
            super::overlap::close_overlaps(&*self.store, self.clock.now(), task).await
        {
            eprintln!(
                "axl: failed to end the PR overlaps of task {}: {e}",
                task.id
            );
        }
        if let Some(bus) = &self.events {
            // Capture participating projects once for every subscriber of this change.
            let extra_projects = match self.store.task_projects(task.id).await {
                Ok(projects) => projects,
                Err(e) => {
                    eprintln!("axl: failed to read projects of task {}: {e}", task.id);
                    Vec::new()
                }
            };
            bus.emit(Event::TaskChanged {
                id: task.id,
                project_id: task.project_id,
                status: task.status,
                kind,
                audience: Some(TaskAudience {
                    owner_agent_id: task.owner_agent_id,
                    creator_agent_id: task.created_by.ids().0,
                    extra_projects,
                }),
            })
            .await;
        }
    }

    /// Publishes the tasks a committed write unblocked: each change and its thread note, then
    /// wakes whoever should act on it. The store wrote each release once, so this runs once.
    ///
    /// - A `waiting_on` dependent given back to its live owner (`claimed`): the owner is
    ///   woken (`DependencyReady`, naming the blocker, its stage and version), now if idle,
    ///   else when its turn ends.
    /// - A `waiting_on` dependent reopened (its owner's session ended) and a task released
    ///   from its `blocked-by` blockers (`Unblocked::dependencies`) are new work again: each
    ///   is announced as a new task (`WakeService::announce_new_task`, under
    ///   `work.wake_on_new_task`). When that woke and deferred nobody and the task is
    ///   sanctioned, it is routed through the queue, so it is `queued` and placed on the next
    ///   idle session, with a `not_routed` event saying why nobody took it now.
    pub(crate) async fn unblocked(&self, unblocked: &[Unblocked]) {
        for u in unblocked {
            self.changed(&u.task, TaskEventKind::Unblocked).await;
            self.message_created(&u.note).await;
            let Some(wake) = &self.wake else {
                continue;
            };
            if !u.dependencies && u.task.status == TaskStatus::Claimed {
                if let Err(e) = wake
                    .wake_owner(&u.task, WakeTrigger::DependencyReady, None)
                    .await
                {
                    eprintln!("axl: failed to wake the owner of task {}: {e}", u.task.id);
                }
                continue;
            }
            if u.task.status != TaskStatus::Open {
                continue;
            }
            match wake.announce_new_task(&u.task, None).await {
                Ok(announced) if !announced.reached() && u.task.sanctioned => {
                    // Not a bypass of `work.wake_on_new_task`: that setting governs the
                    // fan-out of unsanctioned work. A sanctioned open task is the queue's
                    // (`Store::list_queued`), which `place_queued` routes on every tick and
                    // idle report whatever the setting; this only does it now, visibly.
                    if let Err(e) = wake.route_queued(&u.task, WakeTrigger::Queue).await {
                        eprintln!("axl: failed to route unblocked task {}: {e}", u.task.id);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("axl: failed to announce unblocked task {}: {e}", u.task.id);
                }
            }
        }
    }

    pub(crate) async fn message_created(&self, message: &Message) {
        if let Some(bus) = &self.events {
            bus.emit(Event::MessageCreated {
                id: message.id,
                to: message.to,
                project_id: message.project_id,
            })
            .await;
        }
    }

    /// After a committed change to `task` (`kind` is the event the store recorded): publishes
    /// it and, for a child, tells the coordinator (spec section 8). A child that is blocked,
    /// done (also through delivery) or cancelled posts a message into the parent's thread
    /// (delivered to the parent's owner and creator), as does the closing of the last open
    /// child (`children_complete`: the tasks the store recorded it on). `ancestors` are the
    /// parents the store moved in the same change (to `review`, `delivering`, `done` or
    /// `cancelled`), as it left them: each is published, and one moved to `delivering` or
    /// `done` is announced to its own parent in turn, up the tree as far as the change
    /// reached. A parent not in `ancestors` did not move, whatever its timestamps say. A
    /// parent Axle created finishes on its own when its last child closes (closed and moved
    /// to anything but `review`): its note lists each child's outcome, and the finish is
    /// announced to its own parent like a child's.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn announce(
        &self,
        task: &Task,
        kind: TaskEventKind,
        note: Option<&str>,
        actor: Actor,
        token: Option<TokenId>,
        children_complete: &[TaskId],
        ancestors: &[Task],
    ) {
        self.changed(task, kind).await;
        let (mut child, mut kind, mut note) = (task.clone(), kind, note);
        while let Some(parent_id) = child.parent_id {
            let moved = ancestors.iter().find(|a| a.id == parent_id);
            let parent = match moved {
                Some(p) => p.clone(),
                None => match self.store.get_task(parent_id).await {
                    Ok(Some(p)) => p,
                    Ok(None) => return,
                    Err(e) => {
                        eprintln!("axl: failed to read parent task {parent_id}: {e}");
                        return;
                    }
                },
            };
            let moved = moved.is_some();
            if matches!(
                kind,
                TaskEventKind::Blocked
                    | TaskEventKind::Done
                    | TaskEventKind::Delivered
                    | TaskEventKind::Cancelled
                    | TaskEventKind::RequestDeclined
            ) {
                self.child_status(&child, &parent, kind, note, actor, token)
                    .await;
            }
            let closed = children_complete.contains(&parent.id);
            // The store recorded `children_complete` on a parent in review, moved or not.
            if closed && parent.status == TaskStatus::Review {
                self.changed(&parent, TaskEventKind::ChildrenComplete).await;
            }
            // A parent Axle created, which the closing of its last child finished.
            let finished = closed
                && moved
                && matches!(
                    parent.status,
                    TaskStatus::Done | TaskStatus::Delivering | TaskStatus::Cancelled
                );
            if finished {
                // Announced to its own parent below as the event the store recorded.
                kind = if parent.status == TaskStatus::Cancelled {
                    TaskEventKind::Cancelled
                } else {
                    TaskEventKind::Done
                };
                self.changed(&parent, kind).await;
                let body = self.outcomes_note(&parent).await;
                self.notify_parent(
                    &parent,
                    actor,
                    token,
                    "subtasks finished",
                    body,
                    Importance::Normal,
                )
                .await;
                child = parent;
                note = None;
                continue;
            }
            if moved {
                match parent.status {
                    TaskStatus::Delivering => {
                        self.changed(&parent, TaskEventKind::StageReached).await;
                    }
                    TaskStatus::Done => {
                        self.changed(&parent, TaskEventKind::Delivered).await;
                    }
                    _ => {}
                }
            }
            if closed {
                let body = format!(
                    "All child tasks are done or cancelled; the parent task is {}.",
                    parent.status
                );
                self.notify_parent(
                    &parent,
                    actor,
                    token,
                    "child tasks complete",
                    body,
                    Importance::High,
                )
                .await;
                return;
            }
            // Only a parent the parent rule moved carries the change further up.
            kind = match parent.status {
                TaskStatus::Done if moved => TaskEventKind::Delivered,
                TaskStatus::Delivering if moved => TaskEventKind::StageReached,
                _ => return,
            };
            child = parent;
            note = None;
        }
    }

    /// The note for a parent Axle created that finished on its own: its status and each
    /// child's outcome (`- <id> "<title>": done | cancelled`).
    async fn outcomes_note(&self, parent: &Task) -> String {
        let head = match parent.status {
            TaskStatus::Cancelled => {
                "Every subtask was cancelled, so Axle cancelled this parent task it had created."
                    .to_string()
            }
            TaskStatus::Delivering => "All subtasks finished. Axle completed this parent task it \
                 had created; it is delivering until its own pull request finishes."
                .to_string(),
            _ => "All subtasks finished, so Axle marked this parent task it had created done."
                .to_string(),
        };
        let filter = TaskFilter {
            parent: Some(parent.id),
            ..TaskFilter::default()
        };
        let children = match self.store.list_tasks(&filter).await {
            Ok(children) => children,
            Err(e) => {
                eprintln!("axl: failed to list child tasks of {}: {e}", parent.id);
                return head;
            }
        };
        let lines: Vec<String> = children
            .iter()
            .map(|c| format!("- {} \"{}\": {}", c.id, c.title, c.status))
            .collect();
        if lines.is_empty() {
            head
        } else {
            format!("{head}\n\n{}", lines.join("\n"))
        }
    }

    /// Tells `parent`'s thread that `child` is blocked, delivering, done or cancelled.
    async fn child_status(
        &self,
        child: &Task,
        parent: &Task,
        kind: TaskEventKind,
        note: Option<&str>,
        actor: Actor,
        token: Option<TokenId>,
    ) {
        let status = match kind {
            TaskEventKind::Blocked => "blocked",
            TaskEventKind::Done | TaskEventKind::Delivered => {
                if child.status == TaskStatus::Delivering {
                    "delivering"
                } else {
                    "done"
                }
            }
            _ => "cancelled",
        };
        let detail = if matches!(
            kind,
            TaskEventKind::Cancelled | TaskEventKind::RequestDeclined
        ) {
            None
        } else {
            note
        };
        let body = match detail.map(str::trim).filter(|d| !d.is_empty()) {
            Some(d) => format!(
                "Child task \"{}\" ({}) is {status}: {d}",
                child.title, child.id
            ),
            None => format!("Child task \"{}\" ({}) is {status}.", child.title, child.id),
        };
        let importance = if kind == TaskEventKind::Blocked {
            Importance::High
        } else {
            Importance::Normal
        };
        self.notify_parent(
            parent,
            actor,
            token,
            &format!("child task {status}"),
            body,
            importance,
        )
        .await;
    }

    /// Posts an automatic message into the parent task's thread.
    async fn notify_parent(
        &self,
        parent: &Task,
        from: Actor,
        token: Option<TokenId>,
        subject: &str,
        body: String,
        importance: Importance,
    ) {
        let message = Message {
            id: MessageId::new(),
            project_id: Some(parent.project_id),
            from,
            to: Address::Task(parent.id),
            subject: Some(subject.to_string()),
            body,
            importance,
            task_id: Some(parent.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        };
        match self.store.insert_message(&message, token).await {
            Ok(stored) => self.message_created(&stored).await,
            Err(e) => {
                eprintln!("axl: failed to notify parent task {}: {e}", parent.id);
                return;
            }
        }
        let Some(wake) = &self.wake else {
            return;
        };
        // The parent's own session closed (or blocked) the child: the note stays in the
        // thread, but waking that session would only echo its own action back.
        let by_owner = matches!(from, Actor::Agent(_, s) if parent.owner_session_id == Some(s));
        // Axle's own note, not a peer's post: outside the peer-wake budget.
        let woken = if by_owner {
            wake.skip_caused_by_owner(parent, WakeTrigger::ChildClosed)
                .await
        } else {
            wake.wake_owner(parent, WakeTrigger::ChildClosed, None)
                .await
                .map(|_| ())
        };
        if let Err(e) = woken {
            eprintln!("axl: failed to wake the owner of task {}: {e}", parent.id);
        }
    }
}
