//! Publishing task changes and telling a parent's thread about its children, shared by the
//! task and delivery services.

use std::sync::Arc;

use crate::clock::Clock;
use crate::delivery::links::RepoRef;
use crate::domain::{
    Actor, Address, Importance, Message, MessageId, MessageKind, Task, TaskEventKind, TaskId,
    TaskStatus, TokenId, WakeTrigger,
};
use crate::events::{Event, EventBus, TaskAudience};
use crate::service::throttle::SessionThrottle;
use crate::service::wake::{RouteOutcome, WakeService};
use crate::store::{NoticeKey, NoticeKind, NoticeWoke, Store, TaskFilter, Unblocked};

/// The changes after which the delivery engine re-reads the task's PRs at once: status
/// moves (claimed, released, blocked, unblocked, review, done or delivering, cancelled,
/// reopened, approvals) and PR links. The engine's own records (stages, CI, merges, overlaps)
/// are left out, so a pass does not nudge itself again.
fn nudges_engine(kind: TaskEventKind) -> bool {
    matches!(
        kind,
        TaskEventKind::Claimed
            | TaskEventKind::Released
            | TaskEventKind::Blocked
            | TaskEventKind::Unblocked
            | TaskEventKind::Review
            | TaskEventKind::Done
            | TaskEventKind::Cancelled
            | TaskEventKind::LeaseExpiredTakeover
            | TaskEventKind::ForceReleased
            | TaskEventKind::ChildrenComplete
            | TaskEventKind::PlanApproved
            | TaskEventKind::RequestApproved
            | TaskEventKind::Reopened
            | TaskEventKind::PrLinked
            | TaskEventKind::PrRelinked
    )
}

/// Publishes events and posts the automatic parent-thread messages. Every failure is logged:
/// the change being announced has already committed.
#[derive(Clone)]
pub(crate) struct Notifier {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    /// The delivery engine's forge host, derived from its configured API URL.
    engine_host: String,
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
        engine_host: String,
    ) -> Self {
        Self {
            store,
            clock,
            engine_host,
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

    pub(super) fn store(&self) -> &dyn Store {
        &*self.store
    }

    pub(super) fn now(&self) -> time::OffsetDateTime {
        self.clock.now()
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
            if kind == TaskEventKind::PrUnlinked {
                self.nudge_remaining_pr(task, bus).await;
            }
        }
        if nudges_engine(kind) {
            self.nudge_engine(task).await;
        }
        if crate::service::delivery::followup::followup_pr(task).is_some() {
            // Boxed: its reads would otherwise sit in every caller's future (#494 overflowed
            // a test's stack).
            Box::pin(self.pusher_note(task)).await;
        }
    }

    /// One pusher per PR: when follow-up `task` comes to be held by a session other than the
    /// owner of the task holding its PR, that task's thread is told who now pushes to the
    /// PR's branch; when it no longer is (done, cancelled, released, taken by the owner), that
    /// the owner may push again, or who still holds the branch when another follow-up of that
    /// PR does. Each note is posted once, against the newest such note about `task`. No wake:
    /// the owner's next wake about the task carries the line too.
    pub(crate) async fn pusher_note(&self, task: &Task) {
        use crate::service::delivery::followup::{
            FREE_SUBJECT, HELD_SUBJECT, pr_task, pushers, pushers_of,
        };
        let now = self.clock.now();
        let read = async {
            let Some((owner, pr)) = pr_task(&*self.store, task).await? else {
                return Ok(None);
            };
            let mut held = pushers(&*self.store, vec![task.clone()], now).await?;
            held.retain(|p| !p.owner_held());
            // Another follow-up of the same PR still holding its branch.
            let other = pushers_of(&*self.store, &owner, now)
                .await?
                .into_iter()
                .find(|p| {
                    p.followup.id != task.id
                        && Some(p.number) == pr.number
                        && p.repo.eq_ignore_ascii_case(&pr.repo)
                });
            let thread = self.store.task_thread(owner.id).await?;
            Ok::<_, crate::store::StoreError>(Some((owner.id, held, other, thread)))
        };
        let (parent, held, other, thread) = match read.await {
            Ok(Some(r)) => r,
            Ok(None) => return,
            Err(e) => {
                eprintln!(
                    "axl: cannot read follow-up {} for its owner note: {e}",
                    task.id
                );
                return;
            }
        };
        let id = crate::domain::short_id(task.id);
        // A note's own follow-up: a held note names it once, a free note starts with it (and
        // may name another holder after).
        let last = thread.iter().rev().find(|m| match m.subject.as_deref() {
            Some(HELD_SUBJECT) => m.body.contains(&format!("(follow-up {id})")),
            Some(FREE_SUBJECT) => m.body.starts_with(&format!("Follow-up {id} ")),
            _ => false,
        });
        let (subject, body) = match (held.first(), last) {
            (Some(p), last) => {
                let body = p.owner_line();
                if last.is_some_and(|m| m.body == body) {
                    return;
                }
                (HELD_SUBJECT, body)
            }
            (None, Some(m)) if m.subject.as_deref() == Some(HELD_SUBJECT) => {
                let state = match task.status {
                    TaskStatus::Done | TaskStatus::Delivering => "done",
                    TaskStatus::Cancelled => "cancelled",
                    _ => "no longer held by another session",
                };
                let body = match other {
                    Some(o) => format!("Follow-up {id} is {state}. {}", o.owner_line()),
                    None => format!(
                        "Follow-up {id} is {state}: you can push again. Fetch first and continue from \
                         the branch on origin (the helper may have rebased it); move commits you \
                         made meanwhile with `git rebase --onto origin/<branch> <your old head>`."
                    ),
                };
                (FREE_SUBJECT, body)
            }
            _ => return,
        };
        // `task` (and the reads above) may be stale: a holder that renewed meanwhile still
        // holds the branch. So the free note goes out only if the follow-up, read again now,
        // is still not held. shortcut: a renewal landing between this read and the insert
        // can still be told "free"; its own announcement re-posts "held" unless it read the
        // thread first. A guarded store write would close that; upgrade if it shows up.
        if subject == FREE_SUBJECT && self.held_now(task).await {
            return;
        }
        let message = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(parent),
            subject: Some(subject.to_string()),
            body,
            importance: Importance::Normal,
            task_id: Some(parent),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        match self.store.insert_message(&message, None).await {
            Ok(stored) => self.message_created(&stored).await,
            Err(e) => eprintln!("axl: cannot post the pusher note on task {parent}: {e}"),
        }
    }

    /// Whether follow-up `task`, read from the store now, is held by a session other than its
    /// PR task's owner. A failed read counts as held: no "free" note on a guess.
    async fn held_now(&self, task: &Task) -> bool {
        use crate::service::delivery::followup::pushers;
        let fresh = match self.store.get_task(task.id).await {
            Ok(Some(t)) => t,
            Ok(None) => return false,
            Err(_) => return true,
        };
        match pushers(&*self.store, vec![fresh], self.clock.now()).await {
            Ok(p) => p.iter().any(|p| !p.owner_held()),
            Err(_) => true,
        }
    }

    /// Recheck the task's remaining current PR after an unlink changes its tracked PR set.
    async fn nudge_remaining_pr(&self, task: &Task, bus: &EventBus) {
        let prs = match self.store.task_prs(&[task.id]).await {
            Ok(prs) => prs,
            Err(e) => {
                eprintln!("axl: failed to read remaining PRs of task {}: {e}", task.id);
                return;
            }
        };
        let Some(pr) = crate::store::current_pr(&prs) else {
            return;
        };
        let Some(repo) = crate::delivery::links::RepoRef::parse(&pr.repo) else {
            return;
        };
        match self.store.get_project(task.project_id).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(e) => {
                eprintln!("axl: failed to read project of task {}: {e}", task.id);
                return;
            }
        }
        if let Err(e) = bus
            .nudge_engine(&self.engine_host, &repo, crate::store::WorkOrigin::Rule)
            .await
        {
            eprintln!(
                "axl: failed to nudge the remaining PR of task {}: {e}",
                task.id
            );
        }
    }

    /// Asks the delivery engine to re-read each repo of `task`'s GitHub PRs now, once per
    /// repo, so a gate that reads the task's state (auto-merge, auto-complete) follows the
    /// change at once instead of at the next reconcile. Nothing while the GitHub source is off
    /// (`EventBus::engine_host`) or the task has no PR. Best effort: the change has committed.
    async fn nudge_engine(&self, task: &Task) {
        let Some(bus) = &self.events else {
            return;
        };
        let Some(host) = bus.engine_host() else {
            return;
        };
        let prs = match self.store.task_prs(&[task.id]).await {
            Ok(prs) => prs,
            Err(e) => {
                eprintln!("axl: failed to read the PRs of task {}: {e}", task.id);
                return;
            }
        };
        let mut repos: Vec<RepoRef> = Vec::new();
        for pr in prs.iter().filter(|p| p.number.is_some()) {
            if let Some(repo) = RepoRef::parse(&pr.repo)
                && !repos.contains(&repo)
            {
                repos.push(repo);
            }
        }
        for repo in repos {
            if let Err(e) = bus
                .nudge_engine(&host, &repo, crate::store::WorkOrigin::Rule)
                .await
            {
                eprintln!(
                    "axl: failed to nudge the delivery engine for {repo} after task {} changed: {e}",
                    task.id
                );
            }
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
    ///
    /// Each wake's outcome is recorded on its notice in the ledger (`dependency_notices`:
    /// `sent`, `deferred` or `none`, with a reason). An FYI (`NoticeKind::Fyi`) only publishes
    /// its note; a notice issued before (`!noticed`) only publishes the change: neither wakes.
    pub(crate) async fn unblocked(&self, unblocked: &[Unblocked]) {
        for u in unblocked {
            if u.kind == NoticeKind::Fyi {
                self.message_created(&u.note).await;
                continue;
            }
            self.changed(&u.task, TaskEventKind::Unblocked).await;
            if !u.noticed {
                continue;
            }
            self.message_created(&u.note).await;
            let (woke, reason) = self.wake_unblocked(u).await;
            let key = NoticeKey {
                dependent: u.task.id,
                blocker: u.blocker,
                stage: u.stage.as_str(),
                kind: NoticeKind::Unblock,
            };
            if let Err(e) = self.store.record_notice_wake(&key, woke, reason).await {
                eprintln!(
                    "axl: failed to record the wake of unblocked task {}: {e}",
                    u.task.id
                );
            }
        }
    }

    /// The owner of `task` was not woken now: `deferred` when a pending wake about it waits
    /// for the owner's turn to end (or its caps), else `none` (paused, quiet hours, or a
    /// session that cannot be woken: the wake log says which).
    async fn owner_wake_deferred(&self, task: &Task) -> (NoticeWoke, &'static str) {
        let Some(session) = task.owner_session_id else {
            return (NoticeWoke::None, "no owner session");
        };
        match self.store.pending_wakes(Some(session)).await {
            Ok(pending) if pending.iter().any(|p| p.task == Some(task.id)) => (
                NoticeWoke::Deferred,
                "owner busy or over its caps: woken when its turn ends",
            ),
            Ok(_) => (NoticeWoke::None, "owner not woken: see the wake log"),
            Err(e) => {
                eprintln!(
                    "axl: failed to read the pending wakes of task {}: {e}",
                    task.id
                );
                (NoticeWoke::None, "owner not woken: see the wake log")
            }
        }
    }

    /// Wakes whoever should act on the unblocked task `u` (see `unblocked`), and says how it
    /// went, for the notice ledger.
    async fn wake_unblocked(&self, u: &Unblocked) -> (NoticeWoke, &'static str) {
        let Some(wake) = &self.wake else {
            return (NoticeWoke::None, "wake-ups are not configured");
        };
        if !u.dependencies && u.task.status == TaskStatus::Claimed {
            return match wake
                .wake_owner(&u.task, WakeTrigger::DependencyReady, None)
                .await
            {
                Ok(Some(_)) => (NoticeWoke::Sent, "owner woken"),
                Ok(None) => self.owner_wake_deferred(&u.task).await,
                Err(e) => {
                    eprintln!("axl: failed to wake the owner of task {}: {e}", u.task.id);
                    (NoticeWoke::None, "owner wake failed")
                }
            };
        }
        if u.task.status != TaskStatus::Open {
            return (NoticeWoke::None, "task is not open");
        }
        match wake.announce_new_task(&u.task, None).await {
            Ok(announced) if announced.woken > 0 => (NoticeWoke::Sent, "announced as new work"),
            Ok(announced) if announced.deferred > 0 => (
                NoticeWoke::Deferred,
                "announced; the wake waits for a turn to end",
            ),
            Ok(_) if u.task.sanctioned => {
                // Not a bypass of `work.wake_on_new_task`: that setting governs the
                // fan-out of unsanctioned work. A sanctioned open task is the queue's
                // (`Store::list_queued`), which `place_queued` routes on every tick and
                // idle report whatever the setting; this only does it now, visibly.
                match wake.route_queued(&u.task, WakeTrigger::Queue).await {
                    Ok(RouteOutcome::Routed { .. }) => (NoticeWoke::Sent, "routed"),
                    Ok(RouteOutcome::Queued) => (NoticeWoke::Deferred, "queued: nobody free"),
                    Ok(RouteOutcome::Paused) => {
                        (NoticeWoke::Deferred, "queued: wake-ups are paused")
                    }
                    Ok(RouteOutcome::Quiet) => (NoticeWoke::Deferred, "queued: quiet hours"),
                    Err(e) => {
                        eprintln!("axl: failed to route unblocked task {}: {e}", u.task.id);
                        (NoticeWoke::None, "routing failed")
                    }
                }
            }
            Ok(_) => (
                NoticeWoke::None,
                "not routed: nobody eligible was woken (see the not_routed event)",
            ),
            Err(e) => {
                eprintln!("axl: failed to announce unblocked task {}: {e}", u.task.id);
                (NoticeWoke::None, "announce failed")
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
        self.up_tree(
            Some(task.clone()),
            task.parent_id,
            kind,
            note,
            actor,
            token,
            children_complete,
            ancestors,
        )
        .await;
    }

    /// A parent the periodic sweep moved on (`Store::sweep_closed_parents`): its released
    /// dependents, then announced up the tree as if its last child had just closed.
    pub(crate) async fn parent_swept(&self, done: &crate::store::Transitioned) {
        self.unblocked(&done.unblocked).await;
        self.up_tree(
            None,
            Some(done.task.id),
            TaskEventKind::ChildrenComplete,
            None,
            Actor::Human,
            None,
            &done.children_complete,
            &done.ancestors,
        )
        .await;
    }

    /// `announce` from `next` up: `child` is the task whose change (`kind`) reached `next`
    /// (`None` when the change is the parent's own, as for the sweep).
    #[allow(clippy::too_many_arguments)]
    async fn up_tree(
        &self,
        mut child: Option<Task>,
        mut next: Option<TaskId>,
        mut kind: TaskEventKind,
        mut note: Option<&str>,
        actor: Actor,
        token: Option<TokenId>,
        children_complete: &[TaskId],
        ancestors: &[Task],
    ) {
        while let Some(parent_id) = next {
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
            ) && let Some(child) = &child
            {
                self.child_status(child, &parent, kind, note, actor, token)
                    .await;
            }
            let closed = children_complete.contains(&parent.id);
            // A running parent's last open child closed: a gate waiting on its children (its
            // own auto-complete) is decided again now, for the parent's PRs.
            if closed && matches!(parent.status, TaskStatus::Claimed | TaskStatus::Blocked) {
                self.nudge_engine(&parent).await;
            }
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
                next = parent.parent_id;
                child = Some(parent);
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
            next = parent.parent_id;
            child = Some(parent);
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
